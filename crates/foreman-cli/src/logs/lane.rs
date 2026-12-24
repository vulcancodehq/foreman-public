use std::borrow::Cow;
use std::collections::{BTreeSet, VecDeque};
use std::io::{self, Write};
use std::ops::ControlFlow;
use std::path::Path;

use chrono::{DateTime, SecondsFormat, Utc};
use foreman_ipc::cli::CliError;
use foreman_ipc::{IpcError, current_euid};
use foreman_protocol::observability::{
    CaptureStatus, GenerationRole, GenerationSummary, LANE_LOG_DIR, LaneDetailParams,
    LaneDetailResult, ListGenerationsParams, ListGenerationsResult, MAX_GENERATIONS_PAGE,
    lane_log_file_name,
};
use foreman_protocol::redact::neutralize_controls;
use foreman_protocol::{
    ERR_NOT_FOUND, EXIT_FINDINGS, EXIT_OK, MAX_CONTROL_FRAME_BYTES, RepoSlug, StatusParams,
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::files::{Line, LogAccess, LogPath, OpenLog, visit_lines};
use super::follow::{Cursor, Look, Pace, UntilInterrupted};
use super::{Output, Selector, notice, stdout};
use crate::local_inspect::checkout_repo;
use crate::rpc_client::RpcClientError;
use crate::{LaneLogArgs, RpcOptions};

/// Looks at the log between two questions to `foremand`.
const LOOKS_PER_CHECK: u32 = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Format {
    Human,
    Raw,
    Json,
}

/// The parts of a stored record that select and print it.
#[derive(Deserialize)]
struct Record<'a> {
    ts_ms: i64,
    r#gen: u32,
    seq: u64,
    #[serde(borrow)]
    stream: Cow<'a, str>,
    #[serde(borrow, default)]
    text: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    event: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    repo: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    role: Option<Cow<'a, str>>,
}

impl Record<'_> {
    /// Whether nothing of this generation's output follows.
    fn is_terminal(&self) -> bool {
        matches!(
            self.event.as_deref(),
            Some("generation_end" | "capture_interrupted" | "cap_reached")
        )
    }
}

/// What `foremand` knows about the generation that is followed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Capture {
    Active,
    Closed(CaptureStatus),
    Offline,
}

pub(super) fn run(
    rpc: RpcOptions<'_>,
    args: LaneLogArgs,
    role: Option<GenerationRole>,
) -> Result<i32, CliError> {
    let format = match (args.raw, rpc.json) {
        (true, true) => return Err(CliError::usage("--raw and --json exclude each other")),
        (true, false) => Format::Raw,
        (false, true) => Format::Json,
        (false, false) => Format::Human,
    };
    let attempt_id = match args.selector {
        Selector::Attempt(id) => id,
        selector => match newest_attempt(rpc, selector, args.repo.as_deref(), role)? {
            Some(id) => id,
            None => return not_found("no started lane matches; see `foreman lanes <REPO> --all`"),
        },
    };
    let detail = match fetch_detail(rpc, attempt_id, args.generation) {
        Ok(Some(detail)) => Some(detail),
        Ok(None) => return not_found(&format!("no lane attempt {attempt_id}")),
        Err(error) if matches!(args.selector, Selector::Attempt(_)) && is_offline(&error) => {
            notice(&format!(
                "{error}; reading the local log without lane details"
            ));
            None
        }
        Err(error) => return Err(CliError::runtime(error.to_string())),
    };
    let summary = match &detail {
        Some(detail) => match select_generation(detail, args.generation, role) {
            Ok(summary) => Some(summary),
            Err(reason) => return not_found(&reason),
        },
        None => None,
    };
    if let (Some(detail), Some(repo)) = (&detail, args.repo.as_deref())
        && !detail.lane.repo.eq_ignore_ascii_case(repo)
    {
        return not_found(&format!(
            "attempt {attempt_id} belongs to {}",
            detail.lane.repo
        ));
    }
    let home = std::env::home_dir()
        .ok_or_else(|| CliError::runtime("cannot find the home directory; set HOME"))?;
    let path = lane_log_path(&home, attempt_id);
    if let Some(name) = summary.and_then(|row| row.log_file.as_deref())
        && name != path.name
    {
        return Err(CliError::runtime(format!(
            "foremand named an unexpected log file {name:?}"
        )));
    }
    let view = LaneView {
        path,
        generation: summary.map(|row| row.generation).or(args.generation),
        summary,
        role,
        repo: args.repo.as_deref(),
        tail: args.tail.map(|count| count as usize),
        format,
    };
    let mut out = stdout();
    if !args.follow {
        return view.show(&mut out);
    }
    let check =
        |generation| capture_state(fetch_detail(rpc, attempt_id, Some(generation)), generation);
    view.follow(&mut out, &mut UntilInterrupted::start()?, check)
}

fn not_found(message: &str) -> Result<i32, CliError> {
    notice(message);
    Ok(EXIT_FINDINGS)
}

fn lane_log_path(home: &Path, attempt_id: Uuid) -> LogPath {
    LogPath {
        dir: home.join(LANE_LOG_DIR),
        name: lane_log_file_name(attempt_id),
        owner: current_euid(),
        access: LogAccess::Private,
    }
}

fn is_offline(error: &RpcClientError) -> bool {
    matches!(
        error,
        RpcClientError::Ipc(IpcError::Connect { source, .. })
            if matches!(
                source.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            )
    )
}

fn decode<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, RpcClientError> {
    serde_json::from_value(value)
        .map_err(|error| RpcClientError::Ipc(IpcError::MalformedResponse(error.to_string())))
}

/// Reads the attempt with the wanted or newest generation. `None` means that it does not exist.
fn fetch_detail(
    rpc: RpcOptions<'_>,
    attempt_id: Uuid,
    generation: Option<u32>,
) -> Result<Option<LaneDetailResult>, RpcClientError> {
    let mut params = LaneDetailParams {
        attempt_id,
        cursor: None,
        max_response_bytes: Some(MAX_CONTROL_FRAME_BYTES),
    };
    loop {
        let page = match rpc.call_unary_raw("observability.lane_detail", &params) {
            Err(RpcClientError::Ipc(IpcError::Remote { code, .. })) if code == ERR_NOT_FOUND => {
                return Ok(None);
            }
            page => decode::<LaneDetailResult>(page?)?,
        };
        let wanted = generation.is_none_or(|wanted| {
            let last = page.generations.last();
            last.is_none_or(|row| row.generation <= wanted)
        });
        params.cursor = page.next_cursor.clone();
        if wanted || params.cursor.is_none() {
            return Ok(Some(page));
        }
    }
}

fn select_generation(
    detail: &LaneDetailResult,
    generation: Option<u32>,
    role: Option<GenerationRole>,
) -> Result<&GenerationSummary, String> {
    let lane = &detail.lane;
    if role.is_some() && lane.role != role {
        return Err(format!("attempt {} is not a design lane", lane.attempt_id));
    }
    let wanted = |row: &&GenerationSummary| generation.is_none_or(|n| row.generation == n);
    let Some(row) = detail.generations.iter().find(wanted) else {
        let what = generation.map_or("a generation".to_owned(), |n| format!("generation {n}"));
        let failure = lane
            .last_start_failure_stage
            .map(|stage| format!("; its last start failed at {stage}"))
            .unwrap_or_default();
        return Err(format!(
            "attempt {} has no record of {what}{failure}",
            lane.attempt_id
        ));
    };
    match row.capture_status {
        CaptureStatus::Pruned | CaptureStatus::Unavailable => Err(format!(
            "the output of generation {} is {}",
            row.generation, row.capture_status
        )),
        _ => Ok(row),
    }
}

/// Reads the state of the followed generation. Only an absent daemon counts as offline.
fn capture_state(
    detail: Result<Option<LaneDetailResult>, RpcClientError>,
    generation: u32,
) -> Result<Capture, CliError> {
    let detail = match detail {
        Ok(Some(detail)) => detail,
        Ok(None) => return Err(CliError::runtime("foremand no longer knows this attempt")),
        Err(error) if is_offline(&error) => return Ok(Capture::Offline),
        Err(error) => return Err(CliError::runtime(error.to_string())),
    };
    let row = detail
        .generations
        .iter()
        .find(|row| row.generation == generation);
    Ok(match row.map(|row| row.capture_status) {
        Some(CaptureStatus::Active) => Capture::Active,
        Some(status) => Capture::Closed(status),
        None => Capture::Closed(CaptureStatus::Unavailable),
    })
}

/// Finds the newest attempt that ran for the issue or pull request in exactly one repository.
fn newest_attempt(
    rpc: RpcOptions<'_>,
    selector: Selector,
    repo: Option<&str>,
    role: Option<GenerationRole>,
) -> Result<Option<Uuid>, CliError> {
    let (issue, pr) = match selector {
        Selector::Attempt(id) => return Ok(Some(id)),
        Selector::Issue(number) => (Some(number), None),
        Selector::Pr(number) => (None, Some(number)),
    };
    let repo = match repo {
        Some(repo) => Some(
            RepoSlug::parse(repo)
                .map(|slug| slug.canonical_key())
                .map_err(|error| CliError::usage(format!("invalid --repo: {error}")))?,
        ),
        None => managed_checkout_repo(rpc)?,
    };
    let mut params = ListGenerationsParams {
        issue,
        pr,
        role,
        limit: Some(if repo.is_some() {
            1
        } else {
            MAX_GENERATIONS_PAGE
        }),
        repo,
        max_response_bytes: Some(MAX_CONTROL_FRAME_BYTES),
        ..ListGenerationsParams::default()
    };
    let mut newest = None;
    let mut repos = BTreeSet::new();
    loop {
        let page = rpc.call_unary("observability.list_generations", &params)?;
        let page: ListGenerationsResult =
            decode(page).map_err(|error| CliError::runtime(error.to_string()))?;
        for row in page.generations {
            newest.get_or_insert(row.attempt_id);
            repos.insert(row.repo);
        }
        params.cursor = page.next_cursor;
        if params.repo.is_some() || params.cursor.is_none() {
            break;
        }
    }
    if repos.len() > 1 {
        let candidates: Vec<_> = repos.into_iter().collect();
        return Err(CliError::usage(format!(
            "several repositories match; pass --repo with one of: {}",
            candidates.join(", ")
        )));
    }
    newest
        .map(|id| {
            Uuid::try_parse(&id)
                .map_err(|_| CliError::runtime(format!("foremand named an invalid attempt {id:?}")))
        })
        .transpose()
}

/// Names the current checkout's repository if `foremand` manages it.
fn managed_checkout_repo(rpc: RpcOptions<'_>) -> Result<Option<String>, CliError> {
    let Some(repo) = checkout_repo()? else {
        return Ok(None);
    };
    let status = rpc.call_unary("status", &StatusParams { repo: None })?;
    let managed = status["repos"]
        .as_array()
        .is_some_and(|repos| repos.iter().any(|row| row["repo"] == repo.as_str()));
    Ok(managed.then_some(repo))
}

struct LaneView<'a> {
    path: LogPath,
    /// `None` selects the newest generation in the file.
    generation: Option<u32>,
    summary: Option<&'a GenerationSummary>,
    /// Restrictions that `foremand` checked, or that the log itself must confirm without it.
    role: Option<GenerationRole>,
    repo: Option<&'a str>,
    tail: Option<usize>,
    format: Format,
}

/// Where the wanted records of a generation are.
struct Located {
    generation: u32,
    from: u64,
    to: u64,
    start: Option<StartFacts>,
}

/// What a generation's `generation_start` record says about it.
struct StartFacts {
    repo: Option<String>,
    role: Option<String>,
}

impl LaneView<'_> {
    /// Finds the last `tail` records of the generation while keeping only their offsets. `None`
    /// means that the log has no record of it.
    fn locate(&self, log: &OpenLog) -> Result<Option<Located>, CliError> {
        let mut generation = self.generation;
        let mut offsets = VecDeque::new();
        let mut found = false;
        let mut start = None;
        let to = visit_lines::<CliError>(&log.file, 0, log.len, |line| {
            let Some(record) = parse(&line) else {
                return Ok(ControlFlow::Continue(()));
            };
            if self.generation.is_none() && generation.is_none_or(|newest| record.r#gen > newest) {
                generation = Some(record.r#gen);
                offsets.clear();
                found = false;
                start = None;
            }
            if generation == Some(record.r#gen) {
                match self.tail {
                    Some(count) => {
                        offsets.push_back(line.offset);
                        if offsets.len() > count {
                            offsets.pop_front();
                        }
                    }
                    None if !found => offsets.push_back(line.offset),
                    None => {}
                }
                found = true;
                if start.is_none() && record.event.as_deref() == Some("generation_start") {
                    start = Some(StartFacts {
                        repo: record.repo.map(Cow::into_owned),
                        role: record.role.map(Cow::into_owned),
                    });
                }
            }
            Ok(ControlFlow::Continue(()))
        })?;
        Ok(generation.filter(|_| found).map(|generation| Located {
            generation,
            from: offsets.front().copied().unwrap_or(to),
            to,
            start,
        }))
    }

    /// Checks the restrictions against the log when `foremand` did not. Returns why the generation
    /// does not meet them, or cannot be shown to.
    fn refusal(&self, located: &Located) -> Option<String> {
        if self.summary.is_some() {
            return None;
        }
        let start = located.start.as_ref();
        let recorded = |fact: Option<&String>| match fact {
            Some(fact) => format!("records {fact:?}"),
            None => "does not say".to_owned(),
        };
        let role = start.and_then(|start| start.role.as_ref());
        let repo = start.and_then(|start| start.repo.as_ref());
        let refused = if let Some(wanted) = self.role
            && role.is_none_or(|role| role != wanted.as_str())
        {
            format!("{wanted} lane; its log {}", recorded(role))
        } else if let Some(wanted) = self.repo
            && repo.is_none_or(|repo| !repo.eq_ignore_ascii_case(wanted))
        {
            format!("lane of {wanted}; its log {}", recorded(repo))
        } else {
            return None;
        };
        Some(format!(
            "generation {} is not known to be a {refused}",
            located.generation
        ))
    }

    fn open(&self) -> Result<Option<(OpenLog, Located)>, CliError> {
        let Some(log) = self.path.open()? else {
            return Ok(None);
        };
        let located = self.locate(&log)?;
        Ok(located.map(|located| (log, located)))
    }

    fn no_records(&self, status: Option<CaptureStatus>) -> Result<i32, CliError> {
        let status = status
            .map(|status| format!("; its log is {status}"))
            .unwrap_or_default();
        not_found(&format!("{} has no records{status}", self.path.display()))
    }

    fn show(&self, out: &mut Output<impl Write>) -> Result<i32, CliError> {
        let Some((log, located)) = self.open()? else {
            return self.no_records(self.summary.map(|row| row.capture_status));
        };
        if let Some(reason) = self.refusal(&located) {
            return not_found(&reason);
        }
        if self.format == Format::Json {
            let head = json!({
                "attempt_id": self.path.name.trim_end_matches(".jsonl"),
                "generation": located.generation,
                "summary": self.summary,
            });
            let head = head.to_string();
            out.write(head.strip_suffix('}').unwrap_or(&head))?;
            out.write(",\"records\":[")?;
        }
        let mut separator: &[u8] = b"";
        visit_lines(&log.file, located.from, located.to, |line| {
            let record = parse(&line).filter(|record| record.r#gen == located.generation);
            if let Some(record) = record {
                if self.format == Format::Json {
                    out.write(separator)?;
                    out.write(line.bytes)?;
                    separator = b",";
                } else {
                    self.print(out, &line, &record)?;
                }
            }
            Ok::<_, CliError>(ControlFlow::Continue(()))
        })?;
        if self.format == Format::Json {
            out.line("]}")?;
        }
        out.flush()?;
        Ok(EXIT_OK)
    }

    fn print(
        &self,
        out: &mut Output<impl Write>,
        line: &Line<'_>,
        record: &Record<'_>,
    ) -> Result<(), CliError> {
        if self.format != Format::Human {
            return out.line(line.bytes);
        }
        let time = DateTime::<Utc>::from_timestamp_millis(record.ts_ms)
            .unwrap_or_default()
            .to_rfc3339_opts(SecondsFormat::Millis, true);
        let text = match &record.text {
            Some(text) => Cow::Borrowed(text.as_ref()),
            None => Cow::Owned(describe_event(line.bytes)),
        };
        out.line(format!(
            "{time} {} {}",
            neutralize_controls(&record.stream),
            neutralize_controls(&text)
        ))
    }

    /// Prints the generation's records as they appear, until it ends.
    fn follow(
        &self,
        out: &mut Output<impl Write>,
        pace: &mut impl Pace,
        mut check: impl FnMut(u32) -> Result<Capture, CliError>,
    ) -> Result<i32, CliError> {
        let offline = self.summary.is_none();
        let opened = self.open()?;
        let mut has_records = opened.is_some();
        let (mut cursor, generation) = match (opened, self.generation) {
            (Some((log, located)), _) => {
                if let Some(reason) = self.refusal(&located) {
                    return not_found(&reason);
                }
                (
                    Cursor::at(self.path.clone(), &log, located.from),
                    located.generation,
                )
            }
            (None, Some(generation)) if !offline => (Cursor::new(self.path.clone()), generation),
            _ => return self.no_records(None),
        };
        let mut last_seq = 0;
        let mut closed = None;
        let mut warned = false;
        let mut looks = 0;
        loop {
            let mut ended = false;
            let look = cursor.read_new(|line| {
                let new = parse(&line)
                    .filter(|record| record.r#gen == generation && record.seq > last_seq);
                let Some(record) = new else {
                    return Ok(ControlFlow::Continue(()));
                };
                last_seq = record.seq;
                has_records = true;
                self.print(out, &line, &record)?;
                ended = record.is_terminal();
                Ok(if ended {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                })
            })?;
            out.flush()?;
            if ended {
                return Ok(EXIT_OK);
            }
            if look == Look::Missing && cursor.is_open() {
                notice(&format!("{} was removed", self.path.display()));
                return Ok(EXIT_OK);
            }
            if closed.is_some() && !has_records {
                return self.no_records(closed);
            }
            if let Some(status) = closed {
                notice(&format!(
                    "generation {generation} ended; its log is {status}"
                ));
                return Ok(EXIT_OK);
            }
            if offline {
                notice(&format!(
                    "foremand is offline and generation {generation} has no end marker; its log cannot grow"
                ));
                return Ok(EXIT_OK);
            }
            if looks % LOOKS_PER_CHECK == 0 {
                match check(generation)? {
                    Capture::Active => warned = false,
                    Capture::Closed(status) => {
                        closed = Some(status);
                        continue;
                    }
                    Capture::Offline if !warned => {
                        warned = true;
                        notice("foremand does not answer; waiting for it or for an end marker");
                    }
                    Capture::Offline => {}
                }
            }
            looks += 1;
            if pace.wait().is_break() {
                return Ok(EXIT_OK);
            }
        }
    }
}

fn parse<'a>(line: &Line<'a>) -> Option<Record<'a>> {
    serde_json::from_slice(line.bytes).ok()
}

/// Renders a metadata record as its event name and the fields behind the envelope.
fn describe_event(record: &[u8]) -> String {
    let Ok(Value::Object(mut fields)) = serde_json::from_slice(record) else {
        return String::new();
    };
    let event = fields.remove("event");
    let mut text = event
        .as_ref()
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_owned();
    for (key, value) in fields {
        if !matches!(key.as_str(), "v" | "ts_ms" | "gen" | "seq" | "stream") && !value.is_null() {
            let value = value
                .as_str()
                .map_or_else(|| value.to_string(), str::to_owned);
            text.push_str(&format!(" {key}={value}"));
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;
    use std::time::Duration;

    use foreman_protocol::{ERR_FORBIDDEN, EXIT_USAGE_OR_ERROR, RpcError};
    use tempfile::TempDir;

    use super::*;
    use crate::rpc_client::RpcClient;

    const ID: Uuid = Uuid::from_u128(1);

    struct Steps<'a>(Vec<Box<dyn FnMut() + 'a>>);

    impl Pace for Steps<'_> {
        fn wait(&mut self) -> ControlFlow<()> {
            if self.0.is_empty() {
                return ControlFlow::Break(());
            }
            self.0.remove(0)();
            ControlFlow::Continue(())
        }
    }

    struct Fixture {
        _tmp: TempDir,
        path: LogPath,
        file: PathBuf,
    }

    impl Fixture {
        fn new(records: &[String]) -> Self {
            let tmp = TempDir::new().unwrap();
            let path = lane_log_path(&tmp.path().canonicalize().unwrap(), ID);
            fs::create_dir_all(&path.dir).unwrap();
            fs::set_permissions(&path.dir, fs::Permissions::from_mode(0o700)).unwrap();
            let file = path.dir.join(&path.name);
            let fixture = Self {
                _tmp: tmp,
                path,
                file,
            };
            fixture.append(records);
            fixture
        }

        fn append(&self, records: &[String]) {
            let mut content = fs::read_to_string(&self.file).unwrap_or_default();
            for record in records {
                content.push_str(record);
                content.push('\n');
            }
            fs::write(&self.file, content).unwrap();
            fs::set_permissions(&self.file, fs::Permissions::from_mode(0o600)).unwrap();
        }

        fn view<'a>(&self, summary: Option<&'a GenerationSummary>) -> LaneView<'a> {
            LaneView {
                path: self.path.clone(),
                generation: summary.map(|row| row.generation),
                summary,
                role: None,
                repo: None,
                tail: None,
                format: Format::Raw,
            }
        }
    }

    fn text(generation: u32, seq: u64, text: &str) -> String {
        json!({"v": 1, "ts_ms": 0, "gen": generation, "seq": seq, "stream": "stdout", "text": text})
            .to_string()
    }

    fn event(generation: u32, seq: u64, event: &str) -> String {
        json!({"v": 1, "ts_ms": 0, "gen": generation, "seq": seq, "stream": "meta", "event": event})
            .to_string()
    }

    fn summary(generation: u32) -> GenerationSummary {
        serde_json::from_value(json!({
            "attempt_id": ID, "generation": generation, "repo": "acme/app", "issue": 1,
            "attempt_num": 1, "current_lane_state": "running", "route": "primary",
            "account": "primary", "started_at_ms": 0, "capture_status": "active",
        }))
        .unwrap()
    }

    fn shown(view: &LaneView<'_>) -> (i32, Vec<String>) {
        let mut out = Vec::new();
        let code = view.show(&mut Output(&mut out)).unwrap();
        let text = String::from_utf8(out).unwrap();
        (code, text.lines().map(str::to_owned).collect())
    }

    fn followed(
        view: &LaneView<'_>,
        steps: Vec<Box<dyn FnMut() + '_>>,
        mut check: impl FnMut(u32) -> Capture,
    ) -> (i32, Vec<String>) {
        let mut out = Vec::new();
        let check = |generation| Ok(check(generation));
        let code = view
            .follow(&mut Output(&mut out), &mut Steps(steps), check)
            .unwrap();
        let text = String::from_utf8(out).unwrap();
        (code, text.lines().map(str::to_owned).collect())
    }

    #[test]
    fn one_generation_is_shown_and_tailed_from_a_shared_file() {
        let records = [
            text(1, 1, "old"),
            text(2, 1, "a"),
            event(1, 2, "generation_end"),
            text(2, 2, "b\u{1b}"),
            event(2, 3, "generation_end"),
        ];
        let log = Fixture::new(&records);
        let newest = [&records[1], &records[3], &records[4]].map(Clone::clone);
        let mut view = log.view(None);
        assert_eq!(shown(&view), (EXIT_OK, newest.to_vec()));
        view.tail = Some(2);
        assert_eq!(shown(&view).1, newest[1..]);
        view.tail = Some(0);
        assert_eq!(shown(&view), (EXIT_OK, Vec::new()));
        view.generation = Some(9);
        assert_eq!(shown(&view).0, EXIT_FINDINGS);
        view.generation = Some(1);
        view.tail = Some(9);
        assert_eq!(shown(&view).1, [records[0].clone(), records[2].clone()]);

        view.format = Format::Human;
        assert_eq!(
            shown(&view).1,
            [
                "1970-01-01T00:00:00.000Z stdout old",
                "1970-01-01T00:00:00.000Z meta generation_end",
            ]
        );
        view.format = Format::Json;
        let document: Value = serde_json::from_str(&shown(&view).1[0]).unwrap();
        assert_eq!(document["generation"], 1);
        assert_eq!(document["records"][0]["text"], "old");

        view.generation = Some(2);
        view.format = Format::Human;
        assert!(shown(&view).1[1].ends_with("b\u{241b}"));
    }

    #[test]
    fn following_ends_with_the_selected_generation_only() {
        let log = Fixture::new(&[text(1, 1, "old"), text(2, 1, "a")]);
        let row = summary(2);
        let steps: Vec<Box<dyn FnMut()>> = vec![
            Box::new(|| log.append(&[event(1, 2, "generation_end"), text(2, 2, "b")])),
            Box::new(|| log.append(&[event(2, 3, "generation_end"), text(3, 1, "later")])),
            Box::new(|| panic!("followed beyond the end")),
        ];
        let (code, lines) = followed(&log.view(Some(&row)), steps, |_| Capture::Active);
        assert_eq!(code, EXIT_OK);
        assert_eq!(
            lines,
            [
                text(2, 1, "a"),
                text(2, 2, "b"),
                event(2, 3, "generation_end")
            ]
        );
    }

    #[test]
    fn following_without_an_end_marker_relies_on_foremand() {
        let row = summary(1);
        let log = Fixture::new(&[text(1, 1, "a")]);
        let mut answers = vec![
            Capture::Offline,
            Capture::Active,
            Capture::Closed(CaptureStatus::Truncated),
        ]
        .into_iter();
        let steps: Vec<Box<dyn FnMut()>> = (0..=2 * LOOKS_PER_CHECK)
            .map(|step| {
                let log = &log;
                Box::new(move || {
                    if step == 2 * LOOKS_PER_CHECK - 1 {
                        log.append(&[text(1, 2, "last")]);
                    }
                }) as Box<dyn FnMut()>
            })
            .collect();
        let (code, lines) = followed(&log.view(Some(&row)), steps, |_| answers.next().unwrap());
        assert_eq!(
            (code, lines),
            (EXIT_OK, vec![text(1, 1, "a"), text(1, 2, "last")])
        );

        let nobody = |_| -> Capture { panic!("asked an offline daemon") };
        let (code, lines) = followed(&log.view(None), Vec::new(), nobody);
        assert_eq!((code, lines.len()), (EXIT_OK, 2));
    }

    #[test]
    fn following_survives_replacement_and_ends_when_the_log_is_removed() {
        let row = summary(2);
        let log = Fixture::new(&[text(1, 1, "old"), text(2, 1, "a"), text(2, 2, "b")]);
        let steps: Vec<Box<dyn FnMut()>> = vec![
            Box::new(|| {
                fs::remove_file(&log.file).unwrap();
                log.append(&[text(2, 2, "b"), text(2, 3, "c")]);
            }),
            Box::new(|| fs::remove_file(&log.file).unwrap()),
            Box::new(|| panic!("followed a removed log")),
        ];
        let (code, lines) = followed(&log.view(Some(&row)), steps, |_| Capture::Active);
        let expected = [text(2, 1, "a"), text(2, 2, "b"), text(2, 3, "c")];
        assert_eq!((code, lines), (EXIT_OK, expected.to_vec()));

        let missing = log.view(Some(&row));
        let steps: Vec<Box<dyn FnMut()>> = vec![
            Box::new(|| {}),
            Box::new(|| log.append(&[text(2, 1, "a"), event(2, 2, "generation_end")])),
        ];
        let (_, lines) = followed(&missing, steps, |_| Capture::Active);
        assert_eq!(lines.len(), 2);
        fs::remove_file(&log.file).unwrap();
        assert_eq!(shown(&missing).0, EXIT_FINDINGS);
    }

    #[test]
    fn following_waits_for_the_first_record_and_reports_a_generation_that_ends_without_one() {
        let row = summary(2);
        let log = Fixture::new(&[text(1, 1, "old")]);
        let steps: Vec<Box<dyn FnMut()>> = vec![
            Box::new(|| {}),
            Box::new(|| log.append(&[text(2, 1, "a"), event(2, 2, "generation_end")])),
        ];
        let (code, lines) = followed(&log.view(Some(&row)), steps, |_| Capture::Active);
        assert_eq!((code, lines.len()), (EXIT_OK, 2));

        let closed = |_| Capture::Closed(CaptureStatus::WriteFailed);
        for (records, tail, expected) in [
            (vec![], None, EXIT_FINDINGS),
            (vec![text(1, 1, "old")], None, EXIT_FINDINGS),
            (vec![text(2, 1, "a")], Some(0), EXIT_OK),
        ] {
            let log = Fixture::new(&records);
            let mut view = log.view(Some(&row));
            view.tail = tail;
            let (code, lines) = followed(&view, Vec::new(), closed);
            assert_eq!((code, lines.len()), (expected, 0), "{records:?}");
        }
    }

    #[test]
    fn following_fails_when_the_daemon_can_no_longer_be_trusted() {
        let row = summary(1);
        let log = Fixture::new(&[text(1, 1, "a")]);
        let tmp = TempDir::new().unwrap();
        let socket = tmp.path().join("f.sock");
        let timeout = Some(Duration::from_secs(5));
        let connect = |uid| RpcClient::connect_with_uid(&socket, uid, timeout, timeout).err();
        let absent = connect(current_euid()).unwrap();
        let _listener = UnixListener::bind(&socket).unwrap();
        let impostor = connect(current_euid() + 1).unwrap();
        let refused = IpcError::from_rpc_error(RpcError::new(ERR_FORBIDDEN, "no"));

        assert_eq!(capture_state(Err(absent), 1).unwrap(), Capture::Offline);
        assert!(capture_state(Ok(None), 1).is_err());
        for (failure, error) in [
            ("impostor", impostor),
            ("refused", refused.into()),
            ("lost connection", IpcError::UnexpectedEof.into()),
        ] {
            let mut answers = vec![Ok(Capture::Active), capture_state(Err(error), 1)].into_iter();
            let steps = (0..LOOKS_PER_CHECK)
                .map(|_| Box::new(|| {}) as Box<dyn FnMut()>)
                .collect();
            let mut out = Vec::new();
            let result =
                log.view(Some(&row))
                    .follow(&mut Output(&mut out), &mut Steps(steps), |_| {
                        answers.next().unwrap()
                    });
            let Err(CliError::Runtime {
                message, exit_code, ..
            }) = result
            else {
                panic!("{failure}: kept following");
            };
            assert_eq!(exit_code, EXIT_USAGE_OR_ERROR, "{failure}");
            assert!(!message.is_empty(), "{failure}");
        }
    }

    #[test]
    fn only_an_absent_daemon_counts_as_offline() {
        let tmp = TempDir::new().unwrap();
        let socket = tmp.path().join("f.sock");
        let timeout = Some(Duration::from_secs(5));
        let connect = |uid| {
            RpcClient::connect_with_uid(&socket, uid, timeout, timeout)
                .err()
                .unwrap()
        };
        assert!(is_offline(&connect(current_euid())));
        let listener = UnixListener::bind(&socket).unwrap();
        let impostor = connect(current_euid() + 1);
        assert!(matches!(
            impostor,
            RpcClientError::Ipc(IpcError::PeerUidMismatch { .. })
        ));
        assert!(!is_offline(&impostor));
        drop(listener);
        assert!(is_offline(&connect(current_euid())));
    }
}
