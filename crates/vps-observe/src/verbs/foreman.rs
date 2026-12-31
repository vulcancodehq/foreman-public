use std::path::Path;

use foreman_protocol::observability::GenerationOutcome;
use foreman_protocol::{
    LaneAccount, LaneResumeReason, LaneState, PrAttentionReason, PressureLevel,
};
use serde::Serialize;
use serde_json::Value;

use crate::child::{GuestUnit, Pipe, Source};
use crate::config::RuntimeConfig;
use crate::error::ObserveError;
use crate::host_config::TargetConfig;
use crate::request::{RecordId, Sequence};
use crate::session::{Session, Sink};
use crate::text::{Fields, Lines, date, name, push_record, word};

pub(super) const FOREMAN: &str = "/usr/local/bin/foreman";
/// `RuntimeMaxSec` of a guest unit, which bounds it even if this process is killed.
pub(super) const SUMMARY_SECS: u32 = 30;
pub(super) const STREAM_SECS: u32 = 3600;

/// Starts `program` in the guest as the founder account.
pub(super) fn guest(
    config: &RuntimeConfig,
    target: &TargetConfig,
    max_secs: u32,
    program: &str,
    args: &[&str],
) -> Result<Source, ObserveError> {
    let unit = GuestUnit::new(config, target);
    let mut argv = vec![
        "-M".to_owned(),
        target.guest.clone(),
        "--quiet".to_owned(),
        "--uid=foreman-founder".to_owned(),
        "--gid=foreman-founder".to_owned(),
        format!("--unit={}", unit.name),
        "--pipe".to_owned(),
        "--wait".to_owned(),
        "--collect".to_owned(),
    ];
    for property in [
        "KillMode=control-group",
        "MemoryMax=128M",
        "TasksMax=16",
        &format!("RuntimeMaxSec={max_secs}"),
    ] {
        argv.extend(["-p".to_owned(), property.to_owned()]);
    }
    argv.extend(
        [
            "--setenv=HOME=/home/foreman-founder",
            "--setenv=FOREMAN_SOCKET=/home/foreman-founder/.local/state/foreman/control/foremand.sock",
            "--",
            program,
        ]
        .into_iter()
        .chain(args.iter().copied())
        .map(str::to_owned),
    );
    let systemd_run: &Path = &config.tools.systemd_run;
    Source::spawn(config, systemd_run, &argv, Some(unit))
}

fn query(
    config: &RuntimeConfig,
    target: &TargetConfig,
    session: &mut Session<'_>,
    args: &[&str],
) -> Result<Value, ObserveError> {
    let source = guest(config, target, SUMMARY_SECS, FOREMAN, args)?;
    let output = session.collect(source)?;
    serde_json::from_slice(&output).map_err(|_| ObserveError::SourceInvalid)
}

pub(super) fn is_pinned(pin: &str, repo: Option<&str>) -> bool {
    repo.is_some_and(|repo| repo.eq_ignore_ascii_case(pin))
}

/// Reads the rows of the pinned repository. A row that names none belongs to no repository.
fn pinned_rows<'a>(
    pin: &'a str,
    answer: Fields<'a>,
    key: &str,
) -> impl Iterator<Item = Fields<'a>> + use<'a> {
    answer
        .rows(key)
        .filter(move |row| is_pinned(pin, row.text("repo")))
}

fn attempt_id(fields: Fields<'_>) -> Option<String> {
    record_id(fields, "attempt_id")
}

pub(super) fn record_id(fields: Fields<'_>, key: &str) -> Option<String> {
    let id = RecordId::try_from(fields.text(key)?.to_owned()).ok()?;
    Some(id.as_str().to_owned())
}

/// `foreman status` prints Unix seconds, and `foreman lanes` prints RFC 3339.
#[derive(Serialize)]
#[serde(untagged)]
enum Time {
    Unix(i64),
    Printed(String),
}

fn time(fields: Fields<'_>, key: &str) -> Option<Time> {
    let printed = || fields.text(key).and_then(date).map(Time::Printed);
    fields.signed(key).map(Time::Unix).or_else(printed)
}

#[derive(Serialize)]
struct ActiveLane<'a> {
    attempt_id: String,
    repo: &'a str,
    issue: u64,
    attempt_num: u64,
    state: LaneState,
    skill: Option<&'static str>,
    route: Option<String>,
    account: Option<LaneAccount>,
    pr_number: Option<u64>,
    started_at: Option<Time>,
}

/// Names the skills of Pair, and tells no more of another one than that it is custom.
fn skill(text: &str) -> Option<&'static str> {
    match text {
        "pair:implement" => Some("pair:implement"),
        "pair:design" => Some("pair:design"),
        _ => (!text.trim().is_empty()).then_some("custom"),
    }
}

fn active_lane<'a>(repo: &'a str, row: Fields<'_>) -> Option<ActiveLane<'a>> {
    Some(ActiveLane {
        attempt_id: attempt_id(row)?,
        repo,
        issue: row.unsigned("issue")?,
        attempt_num: row.unsigned("attempt_num")?,
        state: row.variant("state")?,
        skill: row.text("skill").and_then(skill),
        route: row.text("route").and_then(name),
        account: row.variant("account"),
        pr_number: row.unsigned("pr_number"),
        started_at: time(row, "started_at"),
    })
}

#[derive(Serialize)]
struct Repo<'a> {
    repo: &'a str,
    last_sync_at: Option<i64>,
}

#[derive(Serialize)]
struct Sidecar {
    name: String,
    status: String,
}

#[derive(Serialize)]
pub(super) struct Status<'a> {
    event_cursor: i64,
    repos: Vec<Repo<'a>>,
    lanes: Vec<ActiveLane<'a>>,
    open_notices: usize,
    pressure: Option<PressureLevel>,
    sidecars: Vec<Sidecar>,
}

pub(super) fn status<'a>(
    config: &RuntimeConfig,
    target: &'a TargetConfig,
    session: &mut Session<'_>,
) -> Result<Status<'a>, ObserveError> {
    let repo = target.repo.as_str();
    let value = query(config, target, session, &["status", "--json"])?;
    let status = Fields(&value);
    let pressure = status.object("governor").object("pressure");
    Ok(Status {
        event_cursor: status
            .signed("event_cursor")
            .ok_or(ObserveError::SourceInvalid)?,
        repos: pinned_rows(repo, status, "repos")
            .map(|row| Repo {
                repo,
                last_sync_at: row.signed("last_sync_at"),
            })
            .collect(),
        lanes: pinned_rows(repo, status, "lanes")
            .filter_map(|row| active_lane(repo, row))
            .collect(),
        open_notices: pinned_rows(repo, status, "open_notices").count(),
        pressure: pressure.variant("level"),
        sidecars: status
            .rows("sidecars")
            .filter_map(|row| {
                Some(Sidecar {
                    name: row.text("name").and_then(name)?,
                    status: row.text("status").and_then(word)?,
                })
            })
            .collect(),
    })
}

#[derive(Serialize)]
struct Lane<'a> {
    #[serde(flatten)]
    lane: ActiveLane<'a>,
    exit_cause: Option<String>,
    ended_at: Option<Time>,
}

#[derive(Serialize)]
pub(super) struct Lanes<'a> {
    repo: &'a str,
    lanes: Vec<Lane<'a>>,
}

pub(super) fn lanes<'a>(
    config: &RuntimeConfig,
    target: &'a TargetConfig,
    session: &mut Session<'_>,
) -> Result<Lanes<'a>, ObserveError> {
    let repo = target.repo.as_str();
    let value = query(config, target, session, &["lanes", repo, "--json"])?;
    let answer = Fields(&value);
    if !is_pinned(repo, answer.text("repo")) {
        return Err(ObserveError::SourceInvalid);
    }
    let lanes = pinned_rows(repo, answer, "lanes").filter_map(|row| {
        Some(Lane {
            lane: active_lane(repo, row)?,
            exit_cause: row.text("exit_cause").and_then(exit_cause),
            ended_at: time(row, "ended_at"),
        })
    });
    Ok(Lanes {
        repo,
        lanes: lanes.collect(),
    })
}

/// Keeps `<word>`, `exited(<n>)` or `signaled(<n>)` and a known outcome with its cause, as in
/// `exited(0): hand_back (founder_step), left to the founder`. Drops all other text.
fn exit_cause(text: &str) -> Option<String> {
    let (process, result) = text.split_once(": ").unwrap_or((text, ""));
    let ended = match process.strip_suffix(')').and_then(|p| p.split_once('(')) {
        Some((how @ ("exited" | "signaled"), number)) => {
            let number: i32 = number.parse().ok()?;
            format!("{how}({number})")
        }
        _ => word(process)?,
    };
    let (outcome, rest) = result.split_once(' ').unwrap_or((result, ""));
    let Ok(outcome) = outcome.parse::<GenerationOutcome>() else {
        return Some(ended);
    };
    let cause = rest
        .strip_prefix('(')
        .and_then(|rest| rest.split_once(')'))
        .and_then(|(cause, _)| word(cause))
        .map(|cause| format!(" ({cause})"))
        .unwrap_or_default();
    Some(format!("{ended}: {outcome}{cause}"))
}

#[derive(Serialize)]
struct Event<'a> {
    seq: u64,
    repo: &'a str,
    event_type: String,
    attempt_id: Option<String>,
    issue: Option<u64>,
    attempt: Option<u64>,
    pr_number: Option<u64>,
    outcome: Option<String>,
    cause: Option<String>,
    route: Option<String>,
    reason: Option<&'static str>,
}

fn event<'a>(repo: &'a str, line: &[u8]) -> Option<Event<'a>> {
    let value: Value = serde_json::from_slice(line).ok()?;
    let envelope = Fields(&value);
    let event = envelope.object("event");
    let pinned = is_pinned(repo, envelope.text("repo")) && is_pinned(repo, event.text("repo"));
    pinned.then_some(())?;
    let process_outcome = || event.object("exit").text("outcome");
    Some(Event {
        seq: envelope.unsigned("seq")?,
        repo,
        event_type: event.text("type").and_then(word)?,
        attempt_id: attempt_id(event),
        issue: event.unsigned("issue"),
        attempt: event.unsigned("attempt"),
        pr_number: event.unsigned("pr_number").or(event.unsigned("pr")),
        outcome: event
            .text("outcome")
            .or_else(process_outcome)
            .and_then(word),
        cause: event.text("cause").and_then(word),
        route: event.text("route").and_then(name),
        reason: event.text("reason").and_then(reason),
    })
}

/// Many events explain themselves in prose under the same key, so only known codes pass.
fn reason(text: &str) -> Option<&'static str> {
    let resumed = text.parse::<LaneResumeReason>().map(Into::into);
    let attention = || text.parse::<PrAttentionReason>().map(Into::into);
    resumed.or_else(|_| attention()).ok()
}

struct Events<'a>(&'a str, Lines);

impl Sink for Events<'_> {
    fn accept(&mut self, pipe: Pipe, bytes: &[u8], out: &mut Vec<u8>) -> Result<(), ObserveError> {
        if pipe == Pipe::Stdout {
            self.1.push(bytes, |line| {
                if let Some(event) = event(self.0, line) {
                    push_record(out, &event);
                }
            });
        }
        Ok(())
    }
}

pub(super) fn events(
    config: &RuntimeConfig,
    target: &TargetConfig,
    session: &mut Session<'_>,
    since: Sequence,
) -> Result<(), ObserveError> {
    let since = since.get().to_string();
    let args = ["events", "--since", &since, "--json"];
    let source = guest(config, target, STREAM_SECS, FOREMAN, &args)?;
    let mut events = Events(target.repo.as_str(), Lines::default());
    session.relay(source, &mut events, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    const REPO: &str = "acme/observed";

    #[test]
    fn an_exit_cause_keeps_only_its_codes() {
        for (text, shown) in [
            ("stopped", Some("stopped")),
            ("exited(1)", Some("exited(1)")),
            ("signaled(9): killed", Some("signaled(9): killed")),
            (
                "exited(0): hand_back (founder_step), left to the founder",
                Some("exited(0): hand_back (founder_step)"),
            ),
            ("exited(0): see /home/x for the token", Some("exited(0)")),
            (
                "exited(0): ask_user (two words)",
                Some("exited(0): ask_user"),
            ),
            ("spawn failed at /srv/x", None),
            ("exited(x)", None),
        ] {
            assert_eq!(exit_cause(text).as_deref(), shown, "{text}");
        }
    }

    #[test]
    fn events_lose_prose_and_other_repositories() {
        let id = "3f2504e0-4f89-41d3-9a0c-0305e82c3301";
        let line = format!(
            r#"{{"seq":7,"repo":"{REPO}","event":{{"type":"lane_exited","repo":"{REPO}","issue":3,"attempt_id":"{id}","exit":{{"outcome":"exited","code":0}},"outcome":"hand_back","pr":9,"cause":"founder_step","notes":"SECRET","questions":[{{"question":"SECRET"}}],"reason":"SECRET prose","ts_unix":1}}}}"#
        );
        let shown = serde_json::to_value(event(REPO, line.as_bytes())).unwrap();
        assert_eq!(
            shown,
            serde_json::json!({
                "seq": 7, "repo": REPO, "event_type": "lane_exited", "attempt_id": id,
                "issue": 3, "attempt": null, "pr_number": 9, "outcome": "hand_back",
                "cause": "founder_step", "route": null, "reason": null,
            })
        );
        let resumed = line.replace("SECRET prose", "review_changes_requested");
        let shown = event(REPO, resumed.as_bytes()).unwrap();
        assert_eq!(shown.reason, Some("review_changes_requested"));
        for (from, to) in [
            (REPO, "acme/app"),
            (
                r#""event":{"type":"lane_exited","repo":"acme/observed""#,
                r#""event":{"type":"lane_exited","repo":"acme/app""#,
            ),
            (r#""seq":7,"repo":"acme/observed""#, r#""seq":7"#),
            (
                r#""lane_exited","repo":"acme/observed""#,
                r#""lane_exited","repo":null"#,
            ),
            (r#""seq":7"#, r#""seq":"7""#),
            ("lane_exited", "lane exited"),
        ] {
            let refused = line.replacen(from, to, 1);
            assert_ne!(refused, line);
            assert!(event(REPO, refused.as_bytes()).is_none(), "{refused}");
        }
        assert!(event(REPO, &line.as_bytes()[..line.len() - 1]).is_none());
    }
}
