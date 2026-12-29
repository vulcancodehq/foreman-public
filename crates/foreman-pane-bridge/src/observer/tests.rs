use foreman_protocol::{DisplayKind, LaneState};

use super::*;
use crate::model::{AgentState, BlockedKind, Gap, LogEnding, LogStream, WarningKind};

mod coordinator;
mod sidecars;

const REPO: &str = "acme/app";
const MINUTE: i64 = 60_000;

fn attempt(n: u8) -> Uuid {
    format!("a1b2c3{n:02x}-4f89-41d3-9a0c-0305e82c3301")
        .parse()
        .unwrap()
}

fn row(n: u8, state: LaneState) -> LaneRow {
    LaneRow {
        attempt: attempt(n),
        repo: REPO.to_owned(),
        issue: u64::from(n),
        attempt_num: 1,
        state,
        route: Some("default".to_owned()),
        account: None,
        pr: None,
        exit_cause: None,
        started_at: None,
        ended_at: None,
    }
}

fn snapshot(event_cursor: i64, lanes: Vec<LaneRow>) -> Input {
    Input::Status(Some(StatusSnapshot {
        event_cursor,
        repos: vec![REPO.to_owned()],
        lanes,
        open_notices: 0,
        complete: true,
    }))
}

fn running(lanes: &[u8]) -> Vec<LaneRow> {
    lanes.iter().map(|&n| row(n, LaneState::Running)).collect()
}

fn started(n: u8) -> ObserverEvent {
    ObserverEvent::LaneStarted {
        attempt: attempt(n),
        issue: u64::from(n),
    }
}

fn resumed(n: u8) -> ObserverEvent {
    ObserverEvent::LaneResumed {
        attempt: attempt(n),
        issue: u64::from(n),
        reason: Some("conflict".to_owned()),
    }
}

fn exited(n: u8, outcome: &str, pr: Option<u64>) -> ObserverEvent {
    ObserverEvent::LaneExited {
        attempt: attempt(n),
        outcome: Some(outcome.to_owned()),
        cause: None,
        pr,
    }
}

fn stalled(n: u8, attempt_num: u32) -> ObserverEvent {
    ObserverEvent::LaneWarning {
        issue: u64::from(n),
        attempt_num,
        kind: WarningKind::Stalled,
        minutes: Some(20),
    }
}

/// An observer with the latest token of its event stream and a clock that only tests move.
struct Rig {
    observer: Observer,
    stream: u64,
    now: i64,
}

impl Rig {
    fn new(ledger: Ledger) -> Self {
        let config = ObserverConfig {
            repo: None,
            coordinator: None,
            reconcile_ms: MINUTE,
            sidecar_ms: None,
            done_retention_ms: DONE_MS,
        };
        Self {
            observer: Observer::new(config, ledger),
            stream: 0,
            now: 1_000_000,
        }
    }

    /// Starts with these running lanes and cursor 10.
    fn with_lanes(lanes: &[u8]) -> Self {
        let mut rig = Self::new(Ledger::default());
        assert_eq!(rig.send(Input::Tick), [Effect::Ask(Query::Status)]);
        rig.send(snapshot(10, running(lanes)));
        rig
    }

    fn send(&mut self, input: Input) -> Vec<Effect> {
        let effects = self.observer.handle(input, self.now);
        for effect in &effects {
            if let Effect::Subscribe { token, .. } = effect {
                self.stream = *token;
            }
        }
        effects
    }

    fn event(&mut self, seq: i64, event: ObserverEvent) -> Vec<Effect> {
        let repo = REPO.to_owned();
        self.send(Input::Event(
            self.stream,
            SequencedEvent { seq, repo, event },
        ))
    }

    fn wait(&mut self, ms: i64) -> Vec<Effect> {
        self.now += ms;
        self.send(Input::Tick)
    }

    fn shown(&self, n: u8) -> Option<(AgentState, String)> {
        let views = self.observer.views(self.now);
        let view = views.get(&AgentId::lane(attempt(n)))?;
        Some((view.state, view.message.clone()))
    }

    fn panes(&self) -> usize {
        self.observer.views(self.now).len()
    }

    fn seq(&self) -> Option<i64> {
        self.observer.ledger().last_applied_seq
    }

    fn restart(&mut self) {
        let config = self.observer.config.clone();
        let ledger = serde_json::to_vec(self.observer.ledger()).unwrap();
        self.observer = Observer::new(config, serde_json::from_slice(&ledger).unwrap());
    }
}

fn working(message: &str) -> Option<(AgentState, String)> {
    Some((AgentState::Working, message.to_owned()))
}

fn follow_token(effects: &[Effect]) -> u64 {
    let mut tokens = effects.iter().filter_map(|effect| match effect {
        Effect::Follow { token, .. } => Some(*token),
        _ => None,
    });
    tokens.next().expect("a log reader starts")
}

fn record(generation: u32, seq: u64, text: &str) -> LogRecord {
    LogRecord {
        position: Some((generation, seq)),
        lines: vec![LogLine::plain(LogStream::Stdout, text)],
        ending: None,
        designer: false,
        model: None,
    }
}

fn last_record(generation: u32, seq: u64) -> LogRecord {
    LogRecord {
        ending: Some(LogEnding::Generation),
        ..record(generation, seq, "[generation_end: complete]")
    }
}

fn texts(effects: &[Effect]) -> Vec<&str> {
    let lines = effects.iter().filter_map(|effect| match effect {
        Effect::Show(_, line) => Some(line.text.as_str()),
        _ => None,
    });
    lines.collect()
}

#[test]
fn a_record_shows_all_its_lines_and_a_silent_one_still_advances() {
    let mut rig = Rig::new(Ledger::default());
    rig.send(Input::Tick);
    let token = follow_token(&rig.send(snapshot(10, running(&[1]))));
    let with_lines = |seq, texts: &[&str]| LogRecord {
        lines: texts
            .iter()
            .map(|text| LogLine::styled(DisplayKind::Assistant, *text))
            .collect(),
        ..record(1, seq, "")
    };
    for (seq, sent, expected) in [
        (1, &["a", "b"][..], &["a", "b"][..]),
        (2, &[], &[]),
        (2, &["replayed"], &[]),
        (1, &["replayed"], &[]),
        (3, &["c"], &["c"]),
    ] {
        let effects = rig.send(Input::Log(token, with_lines(seq, sent)));
        assert_eq!(texts(&effects), expected, "{seq} {sent:?}");
    }
}

#[test]
fn consecutive_reports_of_the_same_missing_output_show_as_one() {
    let mut rig = Rig::new(Ledger::default());
    rig.send(Input::Tick);
    let token = follow_token(&rig.send(snapshot(10, running(&[1]))));
    let gap = |event: &str, bytes| LogLine::from(Gap::new(event, Some("oversized_record"), bytes));
    let mut seq = 0;
    let mut send = |rig: &mut Rig, lines: Vec<LogLine>| {
        seq += 1;
        let record = LogRecord {
            lines,
            ..record(1, seq, "")
        };
        rig.send(Input::Log(token, record))
    };
    for _ in 0..3 {
        assert_eq!(send(&mut rig, vec![gap("record_omitted", 1024)]), []);
        assert_eq!(send(&mut rig, Vec::new()), []);
    }
    let shown = send(&mut rig, vec![gap("record_suppressed", 100)]);
    assert_eq!(
        texts(&shown),
        ["[record_omitted: oversized_record, 3 KiB, 3 times]"]
    );
    let shown = send(&mut rig, vec![gap("record_suppressed", 0)]);
    assert_eq!(
        texts(&shown),
        ["[record_suppressed: oversized_record, 1 KiB]"]
    );
    let shown = send(&mut rig, vec![LogLine::meta("next")]);
    assert_eq!(
        texts(&shown),
        ["[record_suppressed: oversized_record]", "next"]
    );

    send(&mut rig, vec![gap("record_omitted", 1024)]);
    assert_eq!(texts(&rig.wait(GAP_MS - 1)), [""; 0]);
    send(&mut rig, vec![gap("record_omitted", 1024)]);
    assert_eq!(
        texts(&rig.wait(1)),
        ["[record_omitted: oversized_record, 2 KiB, 2 times]"]
    );
    assert_eq!(texts(&rig.wait(GAP_MS)), [""; 0]);
}

#[test]
fn one_snapshot_gives_the_lanes_and_the_start_of_the_events() {
    let mut rig = Rig::new(Ledger::default());
    assert_eq!(rig.send(Input::Tick), [Effect::Ask(Query::Status)]);
    let effects = rig.send(snapshot(10, running(&[1])));
    assert!(
        matches!(effects[0], Effect::Subscribe { since: 10, .. }),
        "{effects:?}"
    );
    assert_eq!(rig.shown(1), working("implementing (default)"));
    rig.event(10, exited(1, "failed", None));
    assert_eq!(rig.shown(1), working("implementing (default)"));
    rig.event(11, started(2));
    assert_eq!((rig.panes(), rig.seq()), (2, Some(11)));
}

#[test]
fn a_reconnect_updates_tracked_lanes_and_creates_no_historical_pane() {
    let mut rig = Rig::with_lanes(&[1]);
    let stream = rig.stream;
    let ended = Input::EventsEnded(stream);
    assert_eq!(rig.send(ended), [Effect::Ask(Query::Status)]);
    let effects = rig.send(snapshot(14, vec![]));
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::Subscribe { since: 10, .. })),
        "{effects:?}"
    );
    assert_eq!(rig.shown(1), working("implementing (default)"));
    rig.send(Input::Event(
        stream,
        SequencedEvent {
            seq: 11,
            repo: REPO.to_owned(),
            event: exited(1, "failed", None),
        },
    ));
    assert_eq!(rig.seq(), Some(10), "the old stream is ignored");
    rig.event(11, started(2));
    rig.event(12, exited(2, "failed", None));
    rig.event(13, started(3));
    let effects = rig.event(14, exited(1, "ask_user", None));
    assert!(effects.contains(&Effect::Ask(Query::Status)), "{effects:?}");
    assert_eq!(rig.panes(), 1);
    assert_eq!(
        rig.shown(1),
        Some((AgentState::Blocked, "needs founder decision".to_owned()))
    );
    rig.send(snapshot(14, running(&[3])));
    assert_eq!(rig.shown(3), working("implementing (default)"));
}

#[test]
fn a_source_that_keeps_failing_is_asked_less_and_less() {
    let mut rig = Rig::new(Ledger::default());
    rig.send(Input::Tick);
    assert_eq!(rig.send(Input::Status(None)), [Effect::Ask(Query::Status)]);
    for wait in [1_000, 2_000, 4_000, 8_000, 16_000, 30_000, 30_000] {
        assert_eq!(rig.send(Input::Status(None)), []);
        assert_eq!(rig.wait(wait - 1), []);
        assert_eq!(rig.wait(1), [Effect::Ask(Query::Status)]);
    }
}

#[test]
fn a_reset_daemon_starts_the_cursor_again() {
    let mut rig = Rig::with_lanes(&[1]);
    rig.send(Input::EventsEnded(rig.stream));
    let effects = rig.send(snapshot(3, running(&[2])));
    assert!(
        matches!(effects[0], Effect::Subscribe { since: 3, .. }),
        "{effects:?}"
    );
    assert_eq!(rig.shown(2), working("implementing (default)"));
    rig.event(4, exited(2, "stopped", None));
    assert_eq!(rig.shown(2).unwrap().1, "stopped");
}

#[test]
fn only_two_complete_snapshots_end_a_lane_without_an_event() {
    let mut rig = Rig::with_lanes(&[1]);
    for _ in 0..3 {
        rig.wait(MINUTE);
        rig.send(Input::Status(None));
        rig.wait(MINUTE);
        let partial = StatusSnapshot {
            event_cursor: 10,
            repos: vec![],
            lanes: vec![],
            open_notices: 0,
            complete: false,
        };
        rig.send(Input::Status(Some(partial)));
        assert_eq!(rig.shown(1), working("implementing (default)"));
    }
    rig.wait(MINUTE);
    rig.send(snapshot(10, vec![]));
    assert_eq!(rig.shown(1), working("implementing (default)"));
    assert_eq!(rig.wait(CONFIRM_MS), [Effect::Ask(Query::Status)]);
    rig.send(snapshot(10, vec![]));
    assert_eq!(rig.shown(1).unwrap().1, "ended, outcome unknown");
}

#[test]
fn a_snapshot_older_than_the_applied_events_is_asked_for_again() {
    let mut rig = Rig::with_lanes(&[1]);
    assert_eq!(rig.wait(MINUTE), [Effect::Ask(Query::Status)]);
    rig.event(11, started(2));
    rig.send(snapshot(10, vec![]));
    assert_eq!((rig.panes(), rig.seq()), (2, Some(11)));
    assert_eq!(rig.wait(RECHECK_MS), [Effect::Ask(Query::Status)]);

    rig.event(12, exited(2, "failed", None));
    let rows = Input::Lanes(REPO.to_owned(), Some(running(&[1, 2])));
    rig.send(rows);
    assert_eq!(rig.shown(2).unwrap().0, AgentState::Error);
}

#[test]
fn a_warning_waits_five_seconds_for_its_attempt() {
    let mut rig = Rig::with_lanes(&[]);
    let lanes = Effect::Ask(Query::Lanes(REPO.to_owned()));
    assert!(rig.event(11, started(1)).contains(&lanes));
    rig.event(12, stalled(1, 1));
    assert_eq!(rig.shown(1), working("implementing"));
    rig.now += UNRESOLVED_MS - 1;
    rig.send(Input::Lanes(REPO.to_owned(), Some(running(&[1]))));
    let view = &rig.observer.views(rig.now)[&AgentId::lane(attempt(1))];
    assert_eq!((view.state, view.kind), (AgentState::Blocked, None));
    assert_eq!(view.message, "stalled (20m)");

    rig.event(13, resumed(1));
    assert_eq!(rig.shown(1), working("resumed (conflict)"));
    assert!(rig.event(14, stalled(1, 2)).is_empty(), "already asked");
    rig.wait(UNRESOLVED_MS);
    let mut second = running(&[1]);
    second[0].attempt_num = 2;
    rig.send(Input::Lanes(REPO.to_owned(), Some(second)));
    assert_eq!(rig.shown(1), working("resumed (conflict)"));
}

#[test]
fn a_resume_reads_the_newer_generation_in_the_same_pane() {
    let mut rig = Rig::new(Ledger::default());
    rig.send(Input::Tick);
    let old = follow_token(&rig.send(snapshot(10, running(&[1]))));
    assert_eq!(texts(&rig.send(Input::Log(old, record(1, 1, "a")))), ["a"]);
    rig.event(11, exited(1, "exited_with_pr", Some(9)));
    let effects = rig.event(12, resumed(1));
    assert!(effects.contains(&Effect::Unfollow { token: old }));
    let new = follow_token(&effects);
    assert_eq!(rig.panes(), 1);

    assert!(texts(&rig.send(Input::Log(old, record(1, 2, "late")))).is_empty());
    assert!(texts(&rig.send(Input::Log(new, record(1, 1, "a")))).is_empty());
    let end = rig.send(Input::Log(new, last_record(1, 2)));
    assert_eq!(texts(&end).len(), 1);
    assert_eq!(rig.send(Input::LogEnded(new, LogEnd::Ended)), []);
    let new = follow_token(&rig.wait(1_000));
    let shown = rig.send(Input::Log(new, record(4, 1, "newest")));
    assert_eq!(texts(&shown), ["newest"]);
    assert!(texts(&rig.send(Input::Log(new, record(3, 9, "old")))).is_empty());

    rig.wait(DONE_MS);
    assert_eq!(rig.shown(1), working("resumed (conflict)"), "never expires");
}

const DONE_MS: i64 = DEFAULT_DONE_RETENTION_MS;

#[test]
fn a_log_without_records_is_retried_within_bounds() {
    let mut rig = Rig::new(Ledger::default());
    rig.send(Input::Tick);
    let mut token = follow_token(&rig.send(snapshot(10, running(&[1]))));
    let mut starts = 0;
    loop {
        rig.send(Input::LogEnded(token, LogEnd::Ended));
        rig.now += MAX_BACKOFF_MS;
        rig.observer.snapshots.due_at = i64::MAX;
        let effects = rig.send(Input::Tick);
        if effects.is_empty() {
            break;
        }
        token = follow_token(&effects);
        starts += 1;
    }
    assert_eq!(starts, 8);
}

#[test]
fn a_refused_transcript_is_noted_once_and_asked_for_only_after_a_snapshot() {
    let mut rig = Rig::new(Ledger::default());
    rig.send(Input::Tick);
    let token = follow_token(&rig.send(snapshot(10, running(&[1]))));
    let effects = rig.send(Input::LogEnded(token, LogEnd::Refused));
    assert_eq!(texts(&effects), ["transcript disabled by host policy"]);
    assert_eq!(rig.wait(MINUTE - 1), []);
    rig.wait(1);
    let token = follow_token(&rig.send(snapshot(10, running(&[1]))));
    assert_eq!(rig.send(Input::LogEnded(token, LogEnd::Refused)), []);
    let token = follow_token(&rig.event(11, resumed(1)));
    let effects = rig.send(Input::LogEnded(token, LogEnd::Refused));
    assert_eq!(texts(&effects).len(), 1);
}

#[test]
fn pull_request_events_claim_only_what_they_prove() {
    let head = |sha: &str| Some(sha.to_owned());
    let gate = |sha| ObserverEvent::GateHeld {
        pr: 9,
        head: head(sha),
    };
    let moved = |sha| ObserverEvent::HeadChanged {
        pr: 9,
        head: head(sha),
    };
    let armed = |pr| ObserverEvent::ApprovalArmed { pr, issue: None };
    let parked = ObserverEvent::LaneParked {
        attempt: attempt(1),
        pr: Some(9),
    };
    let opened = ObserverEvent::PrOpened {
        pr: 9,
        issues: vec![1],
        head: head("aa"),
        armed: false,
    };
    let done = |message| (AgentState::Done, message);
    let held = (AgentState::Blocked, "gate held (PR #9)");
    let mut rig = Rig::with_lanes(&[1]);
    let steps = [
        (opened, (AgentState::Working, "implementing (default)")),
        (exited(1, "exited_with_pr", Some(9)), done("PR #9 open")),
        (armed(8), done("PR #9 open")),
        (armed(9), done("PR #9 armed")),
        (moved("bb"), done("PR #9 open")),
        (gate("aa"), done("PR #9 open")),
        (gate("bb"), held),
        (moved("bb"), held),
        (moved("cc"), done("PR #9 open")),
        (parked, done("PR #9 armed")),
        (gate("cc"), held),
        (ObserverEvent::PrClosed { pr: 9 }, done("PR #9 closed")),
        (ObserverEvent::PrMerged { pr: 9 }, done("merged (PR #9)")),
    ];
    for (seq, (event, (state, message))) in (11..).zip(steps) {
        let what = format!("{event:?}");
        rig.event(seq, event);
        assert_eq!(rig.shown(1), Some((state, message.to_owned())), "{what}");
    }
    let mut rig = Rig::with_lanes(&[1]);
    rig.event(11, exited(1, "exited_with_pr", Some(9)));
    rig.event(12, ObserverEvent::GateHeld { pr: 9, head: None });
    let view = &rig.observer.views(rig.now)[&AgentId::lane(attempt(1))];
    assert_eq!(view.kind, Some(BlockedKind::Question));
    rig.event(13, ObserverEvent::HeadChanged { pr: 9, head: None });
    assert_eq!(rig.shown(1).unwrap().1, "PR #9 open");
}

#[test]
fn ended_lanes_stay_for_their_time_and_survive_a_restart() {
    let mut rig = Rig::with_lanes(&[1, 2, 3]);
    rig.event(11, exited(1, "exited_with_pr", Some(9)));
    rig.event(12, exited(2, "failed", None));
    rig.event(13, exited(3, "ask_user", None));
    rig.wait(DONE_MS - 1);
    assert_eq!(rig.panes(), 3);
    rig.restart();
    rig.wait(1);
    assert_eq!(rig.panes(), 2);
    rig.wait(23 * 60 * MINUTE);
    rig.send(Input::Dismissed(AgentId::lane(attempt(3))));
    assert_eq!((rig.panes(), rig.shown(3)), (1, None));
    rig.wait(60 * MINUTE);
    assert_eq!(rig.panes(), 0);
}

#[test]
fn the_oldest_retained_pane_makes_room_and_leaves_a_summary() {
    let lanes: Vec<u8> = (1..=70).collect();
    let mut rig = Rig::with_lanes(&lanes);
    for (seq, n) in (11..).zip(1..=69) {
        rig.now += 1;
        let effects = rig.event(seq, exited(n, "ask_user", None));
        let only_reads = effects.iter().all(|effect| {
            !matches!(effect, Effect::Ask(query) if !matches!(query, Query::Status | Query::Lanes(_)))
        });
        assert!(only_reads, "{effects:?}");
    }
    assert_eq!(rig.panes(), MAX_RETAINED + 1);
    assert_eq!((rig.shown(59), rig.shown(60).is_some()), (None, true));
    let history = &rig.observer.ledger().history;
    assert_eq!(history.len(), MAX_HISTORY);
    let last = history.back().unwrap();
    assert_eq!(last.id, AgentId::lane(attempt(59)));
    assert_eq!(last.message, "needs founder decision");
    assert!(rig.shown(70).is_some(), "a running lane is never evicted");
}

#[test]
fn only_the_wanted_repository_is_shown() {
    let mut rig = Rig::new(Ledger::default());
    rig.observer.config.repo = Some("Acme/App".to_owned());
    rig.send(Input::Tick);
    let mut lanes = running(&[1, 2]);
    lanes[1].repo = "acme/other".to_owned();
    rig.send(snapshot(10, lanes));
    assert_eq!((rig.panes(), rig.shown(2)), (1, None));
}

/// Another attempt for the issue of lane 1.
fn retry(n: u8) -> LaneRow {
    LaneRow {
        issue: 1,
        ..row(n, LaneState::Running)
    }
}

#[test]
fn an_approval_that_names_an_issue_reaches_only_its_one_running_attempt() {
    let blocked = Some((AgentState::Blocked, "needs founder decision".to_owned()));
    let armed = Some((AgentState::Done, "PR #9 armed".to_owned()));
    let approval = || ObserverEvent::ApprovalArmed {
        pr: 9,
        issue: Some(1),
    };
    let mut rig = Rig::with_lanes(&[1]);
    rig.event(11, exited(1, "ask_user", None));
    rig.event(12, approval());
    assert_eq!(rig.shown(1), blocked, "no attempt runs");
    let mut second = started(2);
    if let ObserverEvent::LaneStarted { issue, .. } = &mut second {
        *issue = 1;
    }
    rig.event(13, second);
    rig.event(14, approval());
    assert_eq!((rig.shown(1), rig.shown(2)), (blocked.clone(), armed));
    for (seq, event) in (15..).zip([
        ObserverEvent::GateHeld { pr: 9, head: None },
        ObserverEvent::HeadChanged { pr: 9, head: None },
        ObserverEvent::PrClosed { pr: 9 },
        ObserverEvent::PrMerged { pr: 9 },
    ]) {
        rig.event(seq, event);
        assert_eq!(rig.shown(1), blocked);
    }

    let mut rig = Rig::new(Ledger::default());
    rig.send(Input::Tick);
    rig.send(snapshot(10, vec![retry(1), retry(2)]));
    rig.event(11, approval());
    for n in [1, 2] {
        assert_eq!(rig.shown(n), working("implementing (default)"), "two run");
    }
}

#[test]
fn an_ended_lane_follows_its_own_pull_request() {
    let mut rig = Rig::with_lanes(&[1]);
    rig.event(11, exited(1, "exited_with_pr", Some(9)));
    for (seq, event, message) in [
        (
            12,
            ObserverEvent::ApprovalArmed {
                pr: 8,
                issue: Some(1),
            },
            "PR #9 open",
        ),
        (
            13,
            ObserverEvent::ApprovalArmed {
                pr: 9,
                issue: Some(1),
            },
            "PR #9 armed",
        ),
        (14, ObserverEvent::PrMerged { pr: 9 }, "merged (PR #9)"),
    ] {
        rig.event(seq, event);
        assert_eq!(
            rig.shown(1),
            Some((AgentState::Done, message.to_owned())),
            "{seq}"
        );
    }
}

#[test]
fn a_warning_after_a_daemon_reset_reaches_the_new_attempt() {
    for ended in [true, false] {
        let mut rig = Rig::with_lanes(&[1]);
        if ended {
            rig.event(11, exited(1, "failed", None));
        }
        let before = rig.shown(1);
        rig.send(Input::EventsEnded(rig.stream));
        rig.send(snapshot(1, vec![retry(2)]));
        rig.event(2, stalled(1, 1));
        let stalled = Some((AgentState::Blocked, "stalled (20m)".to_owned()));
        assert_eq!((rig.shown(1), rig.shown(2)), (before, stalled), "{ended}");
    }
}

#[test]
fn a_warning_past_its_deadline_is_discarded_before_a_late_answer() {
    let answers = [
        Input::Lanes(REPO.to_owned(), Some(running(&[1]))),
        snapshot(12, running(&[1])),
    ];
    for answer in answers {
        let mut rig = Rig::with_lanes(&[]);
        rig.event(11, started(1));
        rig.event(12, stalled(1, 1));
        rig.now += UNRESOLVED_MS + 1;
        rig.send(answer);
        assert_eq!(rig.shown(1), working("implementing (default)"));
    }
}

#[test]
fn a_restart_for_another_repository_forgets_the_lanes_of_the_first() {
    for (repo, panes) in [(Some("Acme/App"), 1), (Some("acme/b"), 0), (None, 1)] {
        let mut rig = Rig::with_lanes(&[1]);
        rig.event(11, exited(1, "ask_user", None));
        rig.observer.config.repo = repo.map(str::to_owned);
        rig.restart();
        let effects = rig.send(Input::Tick);
        let follows = effects
            .iter()
            .filter(|effect| matches!(effect, Effect::Follow { .. }));
        assert_eq!((rig.panes(), follows.count()), (panes, panes), "{repo:?}");
    }
}

#[test]
fn done_retention_is_configurable_down_to_immediate_reap() {
    let mut rig = Rig::with_lanes(&[1, 2]);
    rig.observer.config.done_retention_ms = 0;
    rig.event(11, exited(1, "hand_back", Some(9)));
    assert_eq!(rig.panes(), 2, "blocked hand-back stays open");
    rig.event(12, ObserverEvent::PrMerged { pr: 9 });
    assert_eq!(
        (rig.panes(), rig.shown(1)),
        (1, None),
        "merged lane expires immediately when done_retention_ms is 0"
    );

    let mut custom = Rig::with_lanes(&[3]);
    custom.observer.config.done_retention_ms = 2 * MINUTE;
    custom.event(11, exited(3, "exited_with_pr", Some(10)));
    custom.wait(2 * MINUTE - 1);
    assert_eq!(custom.panes(), 1);
    custom.wait(1);
    assert_eq!(custom.panes(), 0);
}

#[test]
fn nothing_is_asked_or_shown_before_the_health_of_the_coordinator_was_read() {
    let config = ObserverConfig {
        repo: Some(REPO.to_owned()),
        coordinator: Some((AgentId::coordinator(REPO).unwrap(), MINUTE)),
        reconcile_ms: MINUTE,
        sidecar_ms: None,
        done_retention_ms: DONE_MS,
    };
    let mut observer = Observer::new(config, Ledger::default());
    assert_eq!(
        observer.handle(Input::Tick, 1),
        [Effect::Ask(Query::Health)]
    );
    assert_eq!(observer.handle(Input::Tick, 2), []);
    assert!(observer.awaits_coordinator());
    let effects = observer.handle(Input::Health(None), 3);
    assert_eq!(effects, [Effect::Ask(Query::Status)]);
    assert!(!observer.awaits_coordinator(), "a failure hides no lane");
}
