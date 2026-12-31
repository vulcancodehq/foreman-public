//! The state machine between Foreman and the panes. It is pure: inputs carry the time, and
//! every action is returned as an [`Effect`].

mod coordinator;
mod entry;
mod follow;
mod health;
mod sidecar;

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use foreman_protocol::LaneState;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub use entry::{
    DEFAULT_DONE_RETENTION_MS, DEFAULT_DONE_RETENTION_SECS, Entry, Gate, Phase, Warning,
};
use follow::Follows;
pub use sidecar::{SidecarEntry, TranscriptAnswer};

use crate::model::{
    AgentId, AgentView, CoordinatorHealth, Gap, LaneRow, LogLine, LogRecord, ObserverEvent,
    SequencedEvent, SidecarSnapshot, StatusSnapshot,
};
use crate::source::{LogEnd, Query};

const MAX_RETAINED: usize = 10;
const MAX_HISTORY: usize = 50;
const MAX_ENDED: usize = 64;
const MAX_UNRESOLVED: usize = 64;
/// How long a warning waits for the attempt that it names.
const UNRESOLVED_MS: i64 = 5_000;
/// How long an unseen lane waits for its row, which tells whether it is a designer.
const UNSEEN_MS: i64 = 2_000;
/// How long missed events may take to arrive before the next snapshot counts.
const SETTLE_MS: i64 = 2_000;
const RECHECK_MS: i64 = 1_000;
const CONFIRM_MS: i64 = 5_000;
const STABLE_MS: i64 = 30_000;
const MAX_BACKOFF_MS: i64 = 30_000;
const GAP_MS: i64 = 5_000;

/// Doubles from one second up to 30 seconds.
fn backoff_ms(attempts: u32) -> i64 {
    (1_000_i64 << attempts.min(5)).min(MAX_BACKOFF_MS)
}

#[derive(Debug, Clone)]
pub struct ObserverConfig {
    /// Only this repository is shown.
    pub repo: Option<String>,
    /// The coordinator whose health is read, with the interval.
    pub coordinator: Option<(AgentId, i64)>,
    pub reconcile_ms: i64,
    /// The interval of reading review jobs, assessments and their transcripts, if they are shown.
    pub sidecar_ms: Option<i64>,
    /// How long finished (`done`) lane and sidecar panes stay open after ending.
    pub done_retention_ms: i64,
}

/// A retained pane that had to make room.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Evicted {
    pub id: AgentId,
    pub slug: String,
    pub state: crate::model::AgentState,
    pub message: String,
    pub evicted_at_ms: i64,
}

/// The part of the state that survives a restart.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ledger {
    pub last_applied_seq: Option<i64>,
    pub entries: BTreeMap<AgentId, Entry>,
    #[serde(default)]
    pub sidecars: BTreeMap<AgentId, SidecarEntry>,
    pub history: VecDeque<Evicted>,
}

impl Ledger {
    /// The issue of the tracked attempts with this pull request, if they all agree on one.
    pub fn unique_tracked_issue(&self, repo: &str, pr: Option<u64>) -> Option<u64> {
        let pr = Some(pr?);
        let mut issues = self
            .entries
            .values()
            .filter(|entry| entry.pr == pr && entry.repo.eq_ignore_ascii_case(repo))
            .map(|entry| entry.issue);
        let issue = issues.next()?;
        issues.all(|other| other == issue).then_some(issue)
    }
}

#[derive(Debug, PartialEq)]
pub enum Input {
    Tick,
    Status(Option<StatusSnapshot>),
    Lanes(String, Option<Vec<LaneRow>>),
    Health(Option<CoordinatorHealth>),
    Event(u64, SequencedEvent),
    EventsEnded(u64),
    Log(u64, LogRecord),
    LogEnded(u64, LogEnd),
    Sidecars(Option<SidecarSnapshot>),
    Transcript(AgentId, TranscriptAnswer),
    /// The founder closed every pane of an ended agent.
    Dismissed(AgentId),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    Ask(Query),
    /// Replaces the event stream.
    Subscribe {
        token: u64,
        since: i64,
    },
    Follow {
        token: u64,
        repo: String,
        attempt: Uuid,
    },
    Unfollow {
        token: u64,
    },
    Show(AgentId, LogLine),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Link {
    Down {
        retry_at: i64,
    },
    Connecting,
    Up {
        token: u64,
        since_ms: i64,
        /// Events up to this cursor were missed, not seen live.
        boundary: i64,
    },
}

struct Unresolved {
    repo: String,
    issue: u64,
    attempt_num: u32,
    warning: Warning,
    deadline: i64,
}

/// A lane that started or resumed unseen, and has no pane and no log reader yet.
struct Unseen {
    repo: String,
    deadline: i64,
    /// An answer without the lane was asked for again.
    is_retried: bool,
}

/// A lanes query whose answer is awaited.
struct AskedLanes {
    repo: String,
    /// A lane resumed since, so the answer may tell of the generation before.
    is_stale: bool,
}

/// When the next snapshot is due, and what was applied when the pending one was asked for.
#[derive(Default)]
struct Snapshots {
    due_at: i64,
    asked_at_seq: Option<Option<i64>>,
}

pub struct Observer {
    config: ObserverConfig,
    ledger: Ledger,
    link: Link,
    failures: u32,
    snapshots: Snapshots,
    follows: Follows,
    unresolved: Vec<Unresolved>,
    unseen: BTreeMap<AgentId, Unseen>,
    /// Attempts whose end was seen, so that an older answer cannot bring them back.
    ended: VecDeque<Uuid>,
    asked_lanes: Vec<AskedLanes>,
    health: Option<CoordinatorHealth>,
    /// The status that the pane of the coordinator printed last.
    reported: Option<health::Status>,
    /// Lanes nest under the coordinator, so nothing is shown before its health was asked once.
    awaits_coordinator: bool,
    health_due_at: Option<i64>,
    polls: sidecar::Polls,
    sidecars_due_at: Option<i64>,
    gaps: BTreeMap<AgentId, (Gap, i64)>,
    next_token: u64,
    effects: Vec<Effect>,
}

impl Observer {
    /// Continues from `ledger`, without the lanes of repositories that are not wanted now.
    pub fn new(config: ObserverConfig, ledger: Ledger) -> Self {
        let mut observer = Self {
            awaits_coordinator: config.coordinator.is_some(),
            health_due_at: config.coordinator.as_ref().map(|_| 0),
            sidecars_due_at: config.sidecar_ms.map(|_| 0),
            polls: sidecar::Polls::default(),
            config,
            ledger,
            link: Link::Down { retry_at: 0 },
            failures: 0,
            snapshots: Snapshots::default(),
            follows: Follows::default(),
            unresolved: Vec::new(),
            unseen: BTreeMap::new(),
            ended: VecDeque::new(),
            asked_lanes: Vec::new(),
            health: None,
            reported: None,
            gaps: BTreeMap::new(),
            next_token: 0,
            effects: Vec::new(),
        };
        let mut entries = std::mem::take(&mut observer.ledger.entries);
        entries.retain(|_, entry| observer.wants(&entry.repo));
        observer.ledger.entries = entries;
        let mut sidecars = std::mem::take(&mut observer.ledger.sidecars);
        sidecars.retain(|_, entry| observer.wants(&entry.row.repo));
        observer.ledger.sidecars = sidecars;
        observer
    }

    /// Whether it is still unknown if the coordinator gets a pane.
    pub const fn awaits_coordinator(&self) -> bool {
        self.awaits_coordinator
    }

    pub const fn ledger(&self) -> &Ledger {
        &self.ledger
    }

    /// Everything that should have a pane now.
    pub fn views(&self, now_ms: i64) -> BTreeMap<AgentId, AgentView> {
        let lanes = self.placed_entries().map(|(_, entry)| entry.view());
        let coordinator = self.health.as_ref().zip(self.config.coordinator.as_ref());
        let coordinator = coordinator.zip(self.coordinator_repo());
        let coordinator = coordinator
            .map(|((health, (id, _)), repo)| health::view(id.clone(), repo, health, now_ms / 1000));
        let sidecars = self.ledger.sidecars.values();
        let sidecars = sidecars.map(|entry| self.sidecar_view(entry));
        lanes
            .chain(sidecars)
            .chain(coordinator)
            .map(|view| (view.id.clone(), view))
            .collect()
    }

    /// The lanes that get a pane and a log reader now.
    fn placed_entries(&self) -> impl Iterator<Item = (&AgentId, &Entry)> {
        let entries = self.ledger.entries.iter();
        entries.filter(|(id, _)| !self.unseen.contains_key(*id))
    }

    fn sidecar_view(&self, entry: &SidecarEntry) -> AgentView {
        let row = &entry.row;
        entry.view(self.ledger.unique_tracked_issue(&row.repo, row.pr))
    }

    pub fn handle(&mut self, input: Input, now: i64) -> Vec<Effect> {
        self.unresolved.retain(|warning| warning.deadline > now);
        self.unseen.retain(|_, unseen| unseen.deadline > now);
        match input {
            Input::Tick => {}
            Input::Status(snapshot) => self.on_status(snapshot, now),
            Input::Lanes(repo, rows) => self.on_lanes(&repo, rows, now),
            Input::Health(health) => {
                self.health = health.or(self.health.take());
                self.report_health(now);
                self.awaits_coordinator = false;
                let interval = self.config.coordinator.as_ref().map(|(_, every)| *every);
                self.health_due_at = interval.map(|every| now + every);
            }
            Input::Event(token, event) => self.on_event(token, event, now),
            Input::EventsEnded(token) => self.on_events_ended(token, now),
            Input::Log(token, record) => self.on_log(token, record, now),
            Input::LogEnded(token, end) => {
                let id = self.follows.id(token);
                let live = id.and_then(|id| self.ledger.entries.get(id));
                let live = live.is_some_and(Entry::is_live);
                self.effects
                    .extend(self.follows.on_end(token, end, live, now));
            }
            Input::Sidecars(snapshot) => self.on_sidecars(snapshot, now),
            Input::Transcript(id, answer) => {
                let every = self.config.sidecar_ms.unwrap_or_default();
                if let Some(entry) = self.ledger.sidecars.get(&id) {
                    let lines = self.polls.answer(entry, answer, (now, every));
                    self.show(&id, lines, now);
                }
            }
            Input::Dismissed(id) => {
                let lane = self.ledger.entries.get(&id).map(Entry::is_live);
                let sidecar = self.ledger.sidecars.get(&id).map(SidecarEntry::is_live);
                if lane.or(sidecar) == Some(false) {
                    self.forget(&id);
                }
            }
        }
        self.settle(now);
        std::mem::take(&mut self.effects)
    }

    fn token(&mut self) -> u64 {
        self.next_token += 1;
        self.next_token
    }

    fn wants(&self, repo: &str) -> bool {
        let wanted = self.config.repo.as_deref();
        wanted.is_none_or(|wanted| wanted.eq_ignore_ascii_case(repo))
    }

    /// Runs everything whose time has come.
    fn settle(&mut self, now: i64) {
        if self.health_due_at.is_some_and(|due| due <= now) {
            self.health_due_at = None;
            self.effects.push(Effect::Ask(Query::Health));
        }
        let due = self.gaps.iter().filter(|(_, (_, at))| *at <= now);
        for id in due.map(|(id, _)| id.clone()).collect::<Vec<_>>() {
            self.show_gap(&id);
        }
        if self.awaits_coordinator {
            return;
        }
        self.expire(now);
        self.evict(now);
        let connect = match self.link {
            Link::Down { retry_at } => retry_at <= now,
            Link::Connecting => false,
            Link::Up { .. } => self.snapshots.due_at <= now,
        };
        if connect && self.snapshots.asked_at_seq.is_none() {
            if matches!(self.link, Link::Down { .. }) {
                self.link = Link::Connecting;
            }
            self.snapshots.asked_at_seq = Some(self.ledger.last_applied_seq);
            self.effects.push(Effect::Ask(Query::Status));
        }
        self.follow_entries(now);
        self.poll_sidecars(now);
    }

    fn poll_sidecars(&mut self, now: i64) {
        let Some(every) = self.config.sidecar_ms else {
            return;
        };
        if self.sidecars_due_at.is_some_and(|due| due <= now) {
            self.sidecars_due_at = None;
            let repo = self.config.repo.clone();
            self.effects.push(Effect::Ask(Query::Sidecars { repo }));
        }
        let after_panes_reopened = now + every;
        for (id, entry) in &self.ledger.sidecars {
            self.polls.start(id.clone(), after_panes_reopened);
            self.effects.extend(self.polls.ask(entry, now));
        }
    }

    /// Updates tracked jobs, and starts to track the ones that run.
    fn on_sidecars(&mut self, snapshot: Option<SidecarSnapshot>, now: i64) {
        self.sidecars_due_at = self.config.sidecar_ms.map(|every| now + every);
        let Some(snapshot) = snapshot else { return };
        let mut listed = BTreeSet::new();
        let mut changed = Vec::new();
        for row in snapshot.rows {
            let id = row.agent_id();
            if !self.wants(&row.repo) {
                continue;
            }
            listed.insert(id.clone());
            if let Some(entry) = self.ledger.sidecars.get_mut(&id) {
                let before = (entry.is_live(), entry.is_lost);
                let headline = entry.headline();
                entry.update(row, now);
                if entry.headline() != headline {
                    changed.push(id.clone());
                }
                if before != (entry.is_live(), entry.is_lost) {
                    self.polls.hurry(&id, now);
                }
            } else if row.is_active() {
                self.polls.start(id.clone(), now);
                changed.push(id.clone());
                self.ledger.sidecars.insert(id, SidecarEntry::new(row));
            }
        }
        for (id, entry) in &mut self.ledger.sidecars {
            if entry.is_live() && !listed.contains(id) {
                entry.miss(now);
                if !entry.is_live() {
                    self.polls.hurry(id, now);
                    changed.push(id.clone());
                }
            }
        }
        for id in changed {
            if let Some(entry) = self.ledger.sidecars.get(&id) {
                let line = coordinator::sidecar_line(entry);
                let repo = entry.row.repo.clone();
                self.report_activity(&repo, line);
            }
        }
    }

    fn follow_entries(&mut self, now: i64) {
        let missing: Vec<_> = self
            .placed_entries()
            .filter(|(id, _)| self.follows.wants_start(id, now))
            .map(|(id, entry)| (id.clone(), entry.repo.clone(), entry.attempt))
            .collect();
        for (id, repo, attempt) in missing {
            let token = self.token();
            self.follows.start(&id, token);
            self.effects.push(Effect::Follow {
                token,
                repo,
                attempt,
            });
        }
    }

    fn expire(&mut self, now: i64) {
        let done_retention_ms = self.config.done_retention_ms;
        let lanes = self.ledger.entries.iter();
        let sidecars = self.ledger.sidecars.iter();
        let expired: Vec<_> = lanes
            .map(|(id, entry)| (id, entry.expires_at(done_retention_ms)))
            .chain(sidecars.map(|(id, entry)| (id, entry.expires_at(done_retention_ms))))
            .filter(|(_, expires_at)| expires_at.is_some_and(|at| at <= now))
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired {
            self.forget(&id);
        }
    }

    /// Makes room for new panes. The notices of Foreman stay open.
    fn evict(&mut self, now: i64) {
        loop {
            let lanes = self.ledger.entries.values();
            let lanes = lanes.filter_map(|e| Some((e.retained_at?, e.id())));
            let sidecars = self.ledger.sidecars.values();
            let sidecars = sidecars.filter_map(|e| Some((e.retained_at?, e.row.agent_id())));
            let retained = lanes.chain(sidecars);
            if retained.clone().count() <= MAX_RETAINED {
                return;
            }
            let Some((_, oldest)) = retained.min() else {
                return;
            };
            let lane = self.ledger.entries.get(&oldest).map(Entry::view);
            let sidecar = || self.ledger.sidecars.get(&oldest);
            let sidecar = || sidecar().map(|entry| self.sidecar_view(entry));
            let Some(view) = lane.or_else(sidecar) else {
                return;
            };
            self.forget(&view.id);
            self.ledger.history.push_back(Evicted {
                id: view.id,
                slug: view.slug,
                state: view.state,
                message: view.message,
                evicted_at_ms: now,
            });
            while self.ledger.history.len() > MAX_HISTORY {
                self.ledger.history.pop_front();
            }
        }
    }

    fn forget(&mut self, id: &AgentId) {
        self.ledger.entries.remove(id);
        self.ledger.sidecars.remove(id);
        self.polls.remove(id);
        self.unseen.remove(id);
        self.gaps.remove(id);
        self.effects.extend(self.follows.remove(id));
    }

    fn on_status(&mut self, snapshot: Option<StatusSnapshot>, now: i64) {
        let asked_at = self.snapshots.asked_at_seq.take().flatten();
        let connecting = self.link == Link::Connecting;
        let Some(snapshot) = snapshot else {
            self.snapshots.due_at = now + self.config.reconcile_ms;
            if connecting {
                self.disconnect(now);
            }
            return;
        };
        let cursor = snapshot.event_cursor;
        let first = self.ledger.last_applied_seq.is_none();
        let reset = asked_at.is_some_and(|asked_at| cursor < asked_at);
        if reset {
            self.ended.clear();
            self.unresolved.clear();
            for entry in self.ledger.entries.values_mut().filter(|e| e.is_live()) {
                entry.attempt_num = None;
            }
        }
        if first || reset {
            self.ledger.last_applied_seq = Some(cursor);
        }
        let applied = self.ledger.last_applied_seq.unwrap_or(cursor);
        if connecting || reset {
            self.connect(applied, cursor, now);
            if applied < cursor {
                self.snapshots.due_at = now + SETTLE_MS;
                return;
            }
        } else if applied > cursor {
            self.snapshots.due_at = now + RECHECK_MS;
            return;
        }
        self.reconcile(&snapshot, first, now);
    }

    fn connect(&mut self, applied: i64, cursor: i64, now: i64) {
        let token = self.token();
        self.link = Link::Up {
            token,
            since_ms: now,
            boundary: cursor,
        };
        self.effects.push(Effect::Subscribe {
            token,
            since: applied,
        });
    }

    fn disconnect(&mut self, now: i64) {
        let wait = self.failures.checked_sub(1).map_or(0, backoff_ms);
        self.link = Link::Down {
            retry_at: now + wait,
        };
        self.failures = self.failures.saturating_add(1);
    }

    fn on_events_ended(&mut self, ended: u64, now: i64) {
        if let Link::Up {
            token, since_ms, ..
        } = self.link
            && token == ended
        {
            if now - since_ms >= STABLE_MS {
                self.failures = 0;
            }
            self.disconnect(now);
        }
    }

    /// Compares the tracked lanes with a snapshot that is not older than the applied events.
    fn reconcile(&mut self, snapshot: &StatusSnapshot, first: bool, now: i64) {
        self.snapshots.due_at = now + self.config.reconcile_ms;
        for row in &snapshot.lanes {
            self.adopt(row, first, now);
            self.follows.retry(&AgentId::lane(row.attempt));
        }
        if !snapshot.complete {
            return;
        }
        for entry in self.ledger.entries.values_mut().filter(|e| e.is_live()) {
            if snapshot
                .lanes
                .iter()
                .any(|row| row.attempt == entry.attempt)
            {
                entry.missing = 0;
                continue;
            }
            entry.missing += 1;
            if entry.missing > 1 {
                entry.end(Phase::Unknown, now);
            } else {
                self.snapshots.due_at = now + CONFIRM_MS.min(self.config.reconcile_ms);
            }
        }
        self.resolve();
    }

    /// Updates a lane from an active row, or starts to track it.
    fn adopt(&mut self, row: &LaneRow, first: bool, now: i64) {
        let id = AgentId::lane(row.attempt);
        let live = row.state.is_live();
        if !self.wants(&row.repo) || self.ended.contains(&row.attempt) {
            return;
        }
        let parked = first && row.state == LaneState::ParkedArmed;
        if !self.ledger.entries.contains_key(&id) && !live && !parked {
            return;
        }
        let entry = self
            .ledger
            .entries
            .entry(id.clone())
            .or_insert_with(|| Entry::new(row.attempt, &row.repo, row.issue));
        let is_resumed = row.state == LaneState::Running && !entry.is_live();
        if is_resumed {
            entry.resume(None);
            self.effects.extend(self.follows.restart(&id));
        }
        entry.enrich(row);
        self.unseen.remove(&id);
        if !live && entry.is_live() {
            entry.end_as(row, now);
        }
        if is_resumed {
            self.outdate_lanes(&row.repo);
        }
    }

    fn on_lanes(&mut self, repo: &str, rows: Option<Vec<LaneRow>>, now: i64) {
        let mut asked = self.asked_lanes.iter();
        let answered = asked.position(|asked| asked.repo.eq_ignore_ascii_case(repo));
        let answered = answered.map(|index| self.asked_lanes.swap_remove(index));
        if answered.is_some_and(|asked| asked.is_stale) {
            self.ask_lanes(repo);
            return;
        }
        if let Some(rows) = rows {
            for row in &rows {
                self.adopt(row, false, now);
            }
            self.retry_unseen(repo, &rows);
        } else {
            let unseen = &mut self.unseen;
            unseen.retain(|_, unseen| !unseen.repo.eq_ignore_ascii_case(repo));
        }
        self.resolve();
    }

    /// Asks again for lanes that started after the answered query was sent.
    fn retry_unseen(&mut self, repo: &str, rows: &[LaneRow]) {
        let mut is_omitted = false;
        for (id, unseen) in &mut self.unseen {
            if !unseen.is_retried
                && unseen.repo.eq_ignore_ascii_case(repo)
                && !rows.iter().any(|row| AgentId::lane(row.attempt) == *id)
            {
                unseen.is_retried = true;
                is_omitted = true;
            }
        }
        if is_omitted {
            self.ask_lanes(repo);
        }
    }

    fn ask_lanes(&mut self, repo: &str) {
        let mut asked = self.asked_lanes.iter();
        if !asked.any(|asked| asked.repo.eq_ignore_ascii_case(repo)) {
            self.asked_lanes.push(AskedLanes {
                repo: repo.to_owned(),
                is_stale: false,
            });
            self.effects
                .push(Effect::Ask(Query::Lanes(repo.to_owned())));
        }
    }

    fn outdate_lanes(&mut self, repo: &str) {
        for asked in &mut self.asked_lanes {
            asked.is_stale |= asked.repo.eq_ignore_ascii_case(repo);
        }
    }

    /// A repeated start still tells who runs the lane. A reader prints only the newest
    /// generation, which Foreman commits together with the event of a resume.
    fn on_log(&mut self, token: u64, mut record: LogRecord, now: i64) {
        let Some(id) = self.follows.id(token).cloned() else {
            return;
        };
        let Some(entry) = self.ledger.entries.get_mut(&id) else {
            return;
        };
        if let Some(start) = record.generation_start.take() {
            entry.designer |= start.designer;
            entry.model = start.model;
            entry.harness = start.harness;
        }
        if self.follows.accept(token, &record).is_some() {
            self.show(&id, record.lines, now);
        }
    }

    fn show(&mut self, id: &AgentId, lines: Vec<LogLine>, now: i64) {
        for line in lines {
            if let (Some((last, _)), Some(gap)) = (self.gaps.get_mut(id), &line.gap)
                && last.absorb(gap)
            {
                continue;
            }
            self.show_gap(id);
            match line.gap {
                Some(gap) => drop(self.gaps.insert(id.clone(), (gap, now + GAP_MS))),
                None => self.effects.push(Effect::Show(id.clone(), line)),
            }
        }
    }

    fn show_gap(&mut self, id: &AgentId) {
        if let Some((gap, _)) = self.gaps.remove(id) {
            self.effects.push(Effect::Show(id.clone(), gap.into()));
        }
    }

    fn on_event(&mut self, from: u64, event: SequencedEvent, now: i64) {
        let Link::Up {
            token, boundary, ..
        } = self.link
        else {
            return;
        };
        let applied = self.ledger.last_applied_seq;
        if token != from || applied.is_some_and(|applied| event.seq <= applied) {
            return;
        }
        self.ledger.last_applied_seq = Some(event.seq);
        if event.seq == boundary {
            self.snapshots.due_at = now;
        }
        if self.wants(&event.repo) {
            let is_missed = event.seq <= boundary;
            if !is_missed {
                self.report_event(&event.repo, &event.event);
            }
            self.apply(&event.repo, event.event, is_missed, now);
        }
    }

    fn apply(&mut self, repo: &str, event: ObserverEvent, is_missed: bool, now: i64) {
        match event {
            ObserverEvent::LaneStarted { attempt, issue } => {
                self.run(repo, (attempt, issue), None, (is_missed, now));
            }
            ObserverEvent::LaneResumed {
                attempt,
                issue,
                reason,
            } => {
                let reason = reason.unwrap_or_else(|| "resumed".to_owned());
                self.run(repo, (attempt, issue), Some(reason), (is_missed, now));
            }
            ObserverEvent::LaneExited {
                attempt,
                outcome,
                cause,
                pr,
            } => self.finish(attempt, now, |entry| {
                entry.pr = pr.or(entry.pr);
                match Phase::exited(outcome.as_deref(), cause.as_deref(), entry.pr) {
                    Phase::PrOpen if entry.phase == Phase::Merged => Phase::Merged,
                    Phase::PrOpen if entry.armed => Phase::PrArmed,
                    phase => phase,
                }
            }),
            ObserverEvent::LaneParked { attempt, pr } => self.finish(attempt, now, |entry| {
                entry.pr = pr.or(entry.pr);
                entry.armed = true;
                Phase::PrArmed
            }),
            ObserverEvent::LaneWarning {
                issue,
                attempt_num,
                kind,
                minutes,
            } => self.warn(Unresolved {
                repo: repo.to_owned(),
                issue,
                attempt_num,
                warning: Warning { kind, minutes },
                deadline: now + UNRESOLVED_MS,
            }),
            event => self.on_pull_request(repo, event, now),
        }
    }

    /// Handles a start or a resume. A missed event creates no pane, and a new lane waits for its
    /// row before it gets one.
    fn run(
        &mut self,
        repo: &str,
        (attempt, issue): (Uuid, u64),
        resumed: Option<String>,
        (is_missed, now): (bool, i64),
    ) {
        let id = AgentId::lane(attempt);
        self.ended.retain(|ended| *ended != attempt);
        if resumed.is_some() {
            self.outdate_lanes(repo);
        }
        self.ask_lanes(repo);
        if !self.ledger.entries.contains_key(&id) {
            if is_missed {
                return;
            }
            let unseen = Unseen {
                repo: repo.to_owned(),
                deadline: now + UNSEEN_MS,
                is_retried: false,
            };
            self.unseen.insert(id.clone(), unseen);
        }
        let entry = self
            .ledger
            .entries
            .entry(id.clone())
            .or_insert_with(|| Entry::new(attempt, repo, issue));
        if resumed.is_some() {
            self.effects.extend(self.follows.restart(&id));
            entry.resume(resumed);
        } else {
            entry.run(None);
        }
    }

    fn finish(&mut self, attempt: Uuid, now: i64, phase: impl FnOnce(&mut Entry) -> Phase) {
        self.ended.push_back(attempt);
        if self.ended.len() > MAX_ENDED {
            self.ended.pop_front();
        }
        if let Some(entry) = self.ledger.entries.get_mut(&AgentId::lane(attempt)) {
            let phase = phase(entry);
            entry.end(phase, now);
        }
    }

    fn warn(&mut self, warning: Unresolved) {
        let repo = warning.repo.clone();
        self.unresolved.push(warning);
        if self.unresolved.len() > MAX_UNRESOLVED {
            self.unresolved.remove(0);
        }
        if self.resolve() {
            self.ask_lanes(&repo);
        }
    }

    /// Joins warnings with running attempts by repository, issue and attempt number. Tells
    /// whether some warning still waits.
    fn resolve(&mut self) -> bool {
        let entries = &mut self.ledger.entries;
        self.unresolved.retain(|waiting| {
            let entry = entries.values_mut().find(|entry| {
                entry.is_live()
                    && entry.repo.eq_ignore_ascii_case(&waiting.repo)
                    && entry.issue == waiting.issue
                    && entry.attempt_num == Some(waiting.attempt_num)
            });
            let Some(entry) = entry else { return true };
            entry.warning = Some(waiting.warning.clone());
            false
        });
        !self.unresolved.is_empty()
    }

    fn on_pull_request(&mut self, repo: &str, event: ObserverEvent, now: i64) {
        let entries = self.ledger.entries.values_mut();
        let mut entries: Vec<_> = entries
            .filter(|entry| entry.repo.eq_ignore_ascii_case(repo))
            .collect();
        let mut running = BTreeMap::<u64, usize>::new();
        for entry in entries.iter().filter(|entry| entry.is_live()) {
            *running.entry(entry.issue).or_default() += 1;
        }
        for entry in &mut entries {
            let is_sole = entry.is_live() && running.get(&entry.issue) == Some(&1);
            let before = entry.state();
            entry.on_pull_request(&event, is_sole);
            if !entry.is_live() && entry.state() != before {
                entry.retained_at = Some(now);
            }
        }
    }
}

#[cfg(test)]
mod tests;
