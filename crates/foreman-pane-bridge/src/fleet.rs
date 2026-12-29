//! The lifecycle of every pane in every multiplexer. Like the observer it is pure: it compares
//! what should be shown with what exists and returns the next [`Action`]s.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::backend::{BackendKind, Found, Launch, Target};
use crate::hub::{HubEvent, PaneKey};
use crate::model::{AgentId, AgentRole, AgentView};
use crate::store::PaneRecords;
use crate::wire::StateUpdate;

/// How long a follower may take to connect.
const READY_MS: i64 = 20_000;
/// Half of the lifetime that the metadata of `herdr` has.
const RENEW_MS: i64 = 30 * 60 * 1000;
const STABLE_MS: i64 = 10 * 60 * 1000;
const DEFER_MS: i64 = 5_000;
const LOCATE_MS: i64 = 30_000;
const MAX_BACKOFF_MS: i64 = 5 * 60 * 1000;
/// A `herdr` pane whose follower never connected may stay open as a shell, so there are few.
const MAX_UNCONNECTED: u32 = 3;

/// The part of a pane that survives a restart.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneRecord {
    pub nonce: String,
    pub target: Option<Target>,
    pub role: AgentRole,
    /// The founder closed this pane of an ended lane.
    pub is_dismissed: bool,
}

/// Work for the thread of one multiplexer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Job {
    Check(Target, String),
    /// Asks whether the pane, with this nonce and repository, should move to another parent.
    Locate(Target, String, String),
    Create(Launch),
    /// Opens a second pane beside the one that it may replace.
    Replace(Launch),
    Start(Target, Launch),
    Report {
        target: Target,
        view: AgentView,
        with_metadata: bool,
    },
    Release(Target, AgentRole),
    Remove(Target, String, AgentRole),
    /// Removes a pane that another one replaced.
    Retire(Target, String, AgentRole),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Checked(Found),
    Located {
        is_misplaced: bool,
    },
    Created(Target),
    /// The replacement with this nonce, or no target if there is none.
    Replaced {
        nonce: String,
        target: Option<Target>,
    },
    /// Creation is waiting for a coordinator parent to appear.
    Deferred,
    /// A pane may be open, but no answer tells which.
    MaybeCreated,
    Started,
    Reported,
    Removed,
    Retired,
    RetireFailed,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Listens for the follower with this nonce.
    Open(PaneKey, String),
    Close(PaneKey),
    /// Lets the connected follower with this nonce take over the pane.
    Promote(PaneKey, String),
    /// Hangs up on the follower of a replacement.
    Abandon(PaneKey),
    Present(PaneKey, StateUpdate),
    Run(PaneKey, Job),
    /// Removes the panes of this bridge that none of these agents has.
    Sweep(BackendKind, Vec<(AgentId, String)>),
    /// Every pane of an ended lane was closed by the founder.
    Dismissed(AgentId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Then {
    Recreate,
    Dismiss,
    Drop,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Replacement {
    nonce: String,
    target: Option<Target>,
    is_connected: bool,
    deadline: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Relocation {
    Resting { look_at: i64 },
    Looking,
    Due,
    Replacing(Replacement),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Stage {
    /// From an earlier run.
    Unchecked {
        retry_at: i64,
    },
    Checking,
    Missing {
        retry_at: i64,
    },
    /// Waiting for a coordinator parent before opening a pane.
    Deferred {
        retry_at: i64,
    },
    Creating,
    Starting,
    Waiting {
        deadline: i64,
    },
    Live {
        since: i64,
        relocation: Relocation,
    },
    Removing(Then),
    RemoveFailed {
        then: Then,
        retry_at: i64,
    },
    Dismissed,
}

struct Retiring {
    target: Target,
    nonce: String,
    retry_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Reported {
    view: AgentView,
    metadata_at: i64,
}

struct Pane {
    record: PaneRecord,
    repo: String,
    stage: Stage,
    attempts: u32,
    /// Panes of `herdr` in a row whose follower never connected.
    unconnected: u32,
    /// Whether the follower connected before its start was confirmed.
    is_ready: bool,
    presented: Option<StateUpdate>,
    reported: Option<Reported>,
    reporting: Option<Reported>,
    report_at: i64,
    retiring: Option<Retiring>,
}

impl Pane {
    fn new(record: PaneRecord, stage: Stage) -> Self {
        Self {
            record,
            repo: String::new(),
            stage,
            attempts: 0,
            unconnected: 0,
            is_ready: false,
            presented: None,
            reported: None,
            reporting: None,
            report_at: 0,
            retiring: None,
        }
    }

    fn launch(&self, key: &PaneKey, slug: &str, sockets: &Path) -> Launch {
        Launch {
            id: key.id.clone(),
            repo: self.repo.clone(),
            role: self.record.role,
            nonce: self.record.nonce.clone(),
            slug: slug.to_owned(),
            socket: socket_path(sockets, &self.record.nonce),
            replaces: None,
        }
    }

    /// Returns when to try again: at once, then after two seconds, doubling.
    fn backoff(&mut self, now: i64) -> i64 {
        let wait = match self.attempts {
            0 => 0,
            attempts => (1_000_i64 << attempts.min(9)).min(MAX_BACKOFF_MS),
        };
        self.attempts += 1;
        now + wait
    }

    /// The follower of `hc` ends first, because a terminal is removed only after its end. The one
    /// of `herdr` ends after the release, because the pane goes away with it.
    fn remove(&mut self, key: &PaneKey, then: Then, now: i64, actions: &mut Vec<Action>) {
        if key.backend == BackendKind::Hc || self.record.target.is_none() {
            actions.push(Action::Close(key.clone()));
        }
        self.retire_replacement(now);
        self.is_ready = false;
        self.presented = None;
        self.reported = None;
        self.reporting = None;
        match &self.record.target {
            Some(target) => {
                let nonce = self.record.nonce.clone();
                let job = Job::Remove(target.clone(), nonce, self.record.role);
                actions.push(Action::Run(key.clone(), job));
                self.stage = Stage::Removing(then);
            }
            None => self.removed(then, now),
        }
    }

    fn never_connected(&mut self, key: &PaneKey, now: i64, actions: &mut Vec<Action>) {
        self.unconnected += u32::from(key.backend == BackendKind::Herdr);
        self.remove(key, Then::Recreate, now, actions);
    }

    fn removed(&mut self, then: Then, now: i64) {
        self.record.target = None;
        self.stage = match then {
            Then::Recreate if self.unconnected >= MAX_UNCONNECTED => {
                Stage::Missing { retry_at: i64::MAX }
            }
            Then::Recreate => Stage::Missing {
                retry_at: self.backoff(now),
            },
            Then::Dismiss => {
                self.record.is_dismissed = true;
                Stage::Dismissed
            }
            Then::Drop => Stage::Dismissed,
        };
    }

    fn failed(&mut self, key: &PaneKey, now: i64, actions: &mut Vec<Action>) {
        match self.stage {
            Stage::Checking => {
                self.stage = Stage::Unchecked {
                    retry_at: self.backoff(now),
                };
            }
            Stage::Creating => self.remove(key, Then::Recreate, now, actions),
            Stage::Starting => self.never_connected(key, now, actions),
            Stage::Removing(then) => {
                self.stage = Stage::RemoveFailed {
                    then,
                    retry_at: self.backoff(now),
                };
            }
            Stage::Live { .. } => {
                self.reporting = None;
                self.report_at = self.backoff(now);
            }
            _ => {}
        }
    }
}

pub struct Fleet {
    backends: Vec<BackendKind>,
    /// Start of every nonce, which marks the panes of this bridge.
    owner: String,
    sockets: PathBuf,
    panes: BTreeMap<PaneKey, Pane>,
    is_swept: bool,
}

impl Fleet {
    pub fn new(
        backends: Vec<BackendKind>,
        owner: String,
        sockets: PathBuf,
        records: PaneRecords,
    ) -> Self {
        let panes = records.into_iter().flat_map(|(backend, records)| {
            records.into_iter().map(move |(id, record)| {
                let stage = match (&record.target, record.is_dismissed) {
                    (_, true) => Stage::Dismissed,
                    (Some(_), false) => Stage::Unchecked { retry_at: 0 },
                    (None, false) => Stage::Missing { retry_at: 0 },
                };
                (PaneKey { backend, id }, Pane::new(record, stage))
            })
        });
        Self {
            panes: panes
                .filter(|(key, _)| backends.contains(&key.backend))
                .collect(),
            backends,
            owner,
            sockets,
            is_swept: false,
        }
    }

    pub fn records(&self) -> PaneRecords {
        let mut records = PaneRecords::new();
        for (key, pane) in &self.panes {
            let of_backend = records.entry(key.backend).or_default();
            of_backend.insert(key.id.clone(), pane.record.clone());
        }
        records
    }

    /// Returns the jobs that take back the reported states before the bridge ends. A report that
    /// is still running counts, because the release waits behind it.
    pub fn release(&self) -> Vec<(PaneKey, Job)> {
        let panes = self.panes.iter();
        let reported = panes.filter(|(_, p)| p.reported.is_some() || p.reporting.is_some());
        reported
            .filter_map(|(key, pane)| {
                let target = pane.record.target.clone()?;
                Some((key.clone(), Job::Release(target, pane.record.role)))
            })
            .collect()
    }

    /// Takes the next step for every pane. Call it after each change and each tick.
    pub fn advance(&mut self, views: &BTreeMap<AgentId, AgentView>, now: i64) -> Vec<Action> {
        let mut actions = Vec::new();
        self.sweep(&mut actions);
        for &backend in &self.backends {
            for (id, view) in views {
                let key = PaneKey {
                    backend,
                    id: id.clone(),
                };
                self.panes.entry(key).or_insert_with(|| {
                    let record = PaneRecord {
                        nonce: String::new(),
                        target: None,
                        role: view.role,
                        is_dismissed: false,
                    };
                    Pane::new(record, Stage::Missing { retry_at: 0 })
                });
            }
        }
        for (key, pane) in &mut self.panes {
            let Some(view) = views.get(&key.id) else {
                pane.discard(key, now, &mut actions);
                continue;
            };
            if matches!(pane.stage, Stage::Deferred { .. }) && !view.live {
                pane.record.is_dismissed = true;
                pane.stage = Stage::Dismissed;
            }
            if pane.is_due(view, now) {
                pane.record.nonce = format!("{}{:016x}", self.owner, fastrand::u64(..));
                pane.record.role = view.role;
                pane.repo.clone_from(&view.repo);
                pane.record.is_dismissed = false;
                pane.is_ready = false;
                pane.stage = Stage::Creating;
                let launch = pane.launch(key, &view.slug, &self.sockets);
                actions.push(Action::Open(key.clone(), launch.nonce.clone()));
                actions.push(Action::Run(key.clone(), Job::Create(launch)));
            }
            pane.advance(key, view, now, &mut actions);
            if pane.is_move_due() {
                let nonce = format!("{}{:016x}", self.owner, fastrand::u64(..));
                let launch = Launch {
                    socket: socket_path(&self.sockets, &nonce),
                    replaces: Some(pane.record.nonce.clone()),
                    nonce: nonce.clone(),
                    ..pane.launch(key, &view.slug, &self.sockets)
                };
                actions.push(Action::Open(key.clone(), nonce.clone()));
                actions.push(Action::Run(key.clone(), Job::Replace(launch)));
                pane.set_relocation(Relocation::Replacing(Replacement {
                    nonce,
                    target: None,
                    is_connected: false,
                    deadline: i64::MAX,
                }));
            }
        }
        for (key, pane) in &mut self.panes {
            pane.retry_retiring(key, now, &mut actions);
        }
        self.panes.retain(|key, pane| {
            views.contains_key(&key.id)
                || pane.retiring.is_some()
                || !matches!(pane.stage, Stage::Dismissed)
        });
        for (id, view) in views.iter().filter(|(_, view)| !view.live) {
            let mut panes = self.panes.iter().filter(|(key, _)| key.id == *id);
            if panes.all(|(_, pane)| pane.stage == Stage::Dismissed) {
                actions.push(Action::Dismissed(view.id.clone()));
            }
        }
        actions
    }

    /// Asks once for the removal of panes that no record explains.
    fn sweep(&mut self, actions: &mut Vec<Action>) {
        if std::mem::replace(&mut self.is_swept, true) {
            return;
        }
        for &backend in &self.backends {
            let known = self.panes.iter().filter(|(key, _)| key.backend == backend);
            let keep = known.map(|(key, pane)| (key.id.clone(), pane.record.nonce.clone()));
            actions.push(Action::Sweep(backend, keep.collect()));
        }
    }

    pub fn on_outcome(
        &mut self,
        key: &PaneKey,
        outcome: Outcome,
        is_live: bool,
        now: i64,
    ) -> Vec<Action> {
        let mut actions = Vec::new();
        let Some(pane) = self.panes.get_mut(key) else {
            return actions;
        };
        match (&pane.stage, outcome) {
            (Stage::Checking, Outcome::Checked(found)) => {
                actions = pane.checked(key, found, now);
            }
            (Stage::Creating, Outcome::Created(target)) => {
                pane.record.target = Some(target.clone());
                let launch = pane.launch(key, "", &self.sockets);
                actions.push(Action::Run(key.clone(), Job::Start(target, launch)));
                pane.stage = Stage::Starting;
            }
            (Stage::Creating, Outcome::Deferred) => {
                actions.push(Action::Close(key.clone()));
                pane.is_ready = false;
                pane.presented = None;
                if is_live {
                    pane.stage = Stage::Deferred {
                        retry_at: now + DEFER_MS,
                    };
                } else {
                    pane.record.is_dismissed = true;
                    pane.stage = Stage::Dismissed;
                }
            }
            (Stage::Creating, Outcome::MaybeCreated) => {
                pane.never_connected(key, now, &mut actions);
            }
            (Stage::Starting, Outcome::Started) => pane.wait(now),
            (Stage::Live { relocation, .. }, Outcome::Located { is_misplaced }) => {
                if *relocation == Relocation::Looking {
                    pane.set_relocation(if is_misplaced {
                        Relocation::Due
                    } else {
                        Relocation::Resting {
                            look_at: now + LOCATE_MS,
                        }
                    });
                }
            }
            (_, Outcome::Replaced { nonce, target }) => {
                if let Some(replacement) = pane.replacement(&nonce) {
                    replacement.deadline = target.as_ref().map_or(now, |_| now + READY_MS);
                    replacement.target = target;
                } else if let Some(target) = target {
                    pane.retire(target, nonce, now);
                }
            }
            (_, Outcome::Retired) => pane.retiring = None,
            (_, Outcome::RetireFailed) => {
                let retry_at = pane.backoff(now);
                if let Some(retiring) = &mut pane.retiring {
                    retiring.retry_at = Some(retry_at);
                }
            }
            (Stage::Live { .. }, Outcome::Reported) => {
                pane.reported = pane.reporting.take();
            }
            (&Stage::Removing(then), Outcome::Removed) => {
                actions.push(Action::Close(key.clone()));
                pane.removed(then, now);
            }
            (_, Outcome::Failed) => pane.failed(key, now, &mut actions),
            _ => {}
        }
        actions
    }

    pub fn on_hub(&mut self, event: HubEvent, is_live: bool, now: i64) -> Vec<Action> {
        let mut actions = Vec::new();
        let (HubEvent::Ready { key, nonce } | HubEvent::Gone { key, nonce }) = &event;
        let Some(pane) = self.panes.get_mut(key) else {
            return actions;
        };
        if pane.record.nonce != *nonce {
            if let Some(replacement) = pane.replacement(nonce) {
                replacement.is_connected = matches!(event, HubEvent::Ready { .. });
                if !replacement.is_connected {
                    replacement.deadline = now;
                }
            }
            return actions;
        }
        pane.is_ready = matches!(event, HubEvent::Ready { .. });
        match pane.stage {
            Stage::Waiting { .. } if pane.is_ready => pane.connected(now),
            Stage::Waiting { .. } => pane.remove(key, Then::Recreate, now, &mut actions),
            Stage::Live { since, .. } if !pane.is_ready => {
                let then = if is_live {
                    Then::Recreate
                } else {
                    Then::Dismiss
                };
                pane.settle(since, now);
                pane.remove(key, then, now, &mut actions);
            }
            _ => {}
        }
        actions
    }
}

pub fn socket_path(sockets: &Path, nonce: &str) -> PathBuf {
    let start = nonce.len().saturating_sub(16);
    sockets.join(format!("{}.sock", nonce.get(start..).unwrap_or(nonce)))
}

impl Pane {
    fn wait(&mut self, now: i64) {
        if self.is_ready {
            self.connected(now);
        } else {
            self.stage = Stage::Waiting {
                deadline: now + READY_MS,
            };
        }
    }

    fn connected(&mut self, now: i64) {
        self.unconnected = 0;
        self.stage = Stage::Live {
            since: now,
            relocation: Relocation::Resting {
                look_at: now + LOCATE_MS,
            },
        };
    }

    fn settle(&mut self, since: i64, now: i64) {
        if now - since >= STABLE_MS {
            self.attempts = 0;
        }
    }

    fn set_relocation(&mut self, next: Relocation) {
        if let Stage::Live { relocation, .. } = &mut self.stage {
            *relocation = next;
        }
    }

    fn replacement(&mut self, nonce: &str) -> Option<&mut Replacement> {
        match &mut self.stage {
            Stage::Live {
                relocation: Relocation::Replacing(replacement),
                ..
            } => Some(replacement).filter(|replacement| replacement.nonce == nonce),
            _ => None,
        }
    }

    fn is_move_due(&self) -> bool {
        let is_due = matches!(
            self.stage,
            Stage::Live {
                relocation: Relocation::Due,
                ..
            }
        );
        is_due && self.retiring.is_none()
    }

    fn relocate(&mut self, key: &PaneKey, view: &AgentView, now: i64, actions: &mut Vec<Action>) {
        let Stage::Live { since, relocation } = &self.stage else {
            return;
        };
        let (since, is_nested) = (*since, view.live && view.role != AgentRole::Coordinator);
        match relocation {
            Relocation::Resting { look_at }
                if is_nested && *look_at <= now && self.retiring.is_none() =>
            {
                if let Some(target) = &self.record.target {
                    let nonce = self.record.nonce.clone();
                    let job = Job::Locate(target.clone(), nonce, view.repo.clone());
                    actions.push(Action::Run(key.clone(), job));
                    self.set_relocation(Relocation::Looking);
                }
            }
            Relocation::Due if !view.live => {
                self.set_relocation(Relocation::Resting { look_at: now });
            }
            Relocation::Replacing(Replacement {
                nonce,
                target: Some(target),
                is_connected: true,
                ..
            }) if view.live => {
                let (nonce, target) = (nonce.clone(), target.clone());
                actions.push(Action::Promote(key.clone(), nonce.clone()));
                self.settle(since, now);
                let nonce = std::mem::replace(&mut self.record.nonce, nonce);
                if let Some(former) = self.record.target.replace(target) {
                    self.retire(former, nonce, now);
                }
                self.connected(now);
            }
            Relocation::Replacing(replacement) if !view.live || replacement.deadline <= now => {
                actions.push(Action::Abandon(key.clone()));
                self.retire_replacement(now);
                let look_at = if view.live {
                    self.backoff(now) + LOCATE_MS
                } else {
                    now
                };
                self.set_relocation(Relocation::Resting { look_at });
            }
            _ => {}
        }
    }

    fn retire_replacement(&mut self, now: i64) {
        if let Stage::Live {
            relocation: Relocation::Replacing(replacement),
            ..
        } = &self.stage
            && let Some(target) = replacement.target.clone()
        {
            self.retire(target, replacement.nonce.clone(), now);
        }
    }

    fn retire(&mut self, target: Target, nonce: String, now: i64) {
        self.retiring = Some(Retiring {
            target,
            nonce,
            retry_at: Some(now),
        });
    }

    fn retry_retiring(&mut self, key: &PaneKey, now: i64, actions: &mut Vec<Action>) {
        if let Some(retiring) = &mut self.retiring
            && retiring.retry_at.is_some_and(|at| at <= now)
        {
            let (target, nonce) = (retiring.target.clone(), retiring.nonce.clone());
            let job = Job::Retire(target, nonce, self.record.role);
            actions.push(Action::Run(key.clone(), job));
            retiring.retry_at = None;
        }
    }

    /// Whether a new pane has to be created now.
    fn is_due(&self, view: &AgentView, now: i64) -> bool {
        match self.stage {
            Stage::Missing { retry_at } => retry_at <= now,
            Stage::Deferred { retry_at } => view.live && retry_at <= now,
            Stage::Dismissed => view.live,
            _ => false,
        }
    }

    fn advance(&mut self, key: &PaneKey, view: &AgentView, now: i64, actions: &mut Vec<Action>) {
        match self.stage {
            Stage::Unchecked { retry_at } if retry_at <= now => {
                if let Some(target) = &self.record.target {
                    let job = Job::Check(target.clone(), self.record.nonce.clone());
                    actions.push(Action::Run(key.clone(), job));
                    self.stage = Stage::Checking;
                }
            }
            Stage::Creating | Stage::Starting => self.present(key, view, actions),
            Stage::Waiting { deadline } if deadline <= now => {
                self.never_connected(key, now, actions);
            }
            Stage::Waiting { .. } => self.present(key, view, actions),
            Stage::Live { .. } => {
                self.present(key, view, actions);
                match key.backend {
                    BackendKind::Hc => self.relocate(key, view, now, actions),
                    BackendKind::Herdr => self.report(key, view, now, actions),
                }
            }
            Stage::RemoveFailed { then, retry_at } if retry_at <= now => {
                self.remove(key, then, now, actions);
            }
            _ => {}
        }
    }

    fn present(&mut self, key: &PaneKey, view: &AgentView, actions: &mut Vec<Action>) {
        let update = StateUpdate::from(view);
        if self.presented.as_ref() != Some(&update) {
            actions.push(Action::Present(key.clone(), update.clone()));
            self.presented = Some(update);
        }
    }

    /// Reports a change to `herdr`, and renews the metadata before `herdr` drops it.
    fn report(&mut self, key: &PaneKey, view: &AgentView, now: i64, actions: &mut Vec<Action>) {
        let last = self.reported.as_ref();
        let with_metadata = last.is_none_or(|last| {
            let is_same = last.view.title == view.title && last.view.role == view.role;
            !is_same || now - last.metadata_at >= RENEW_MS
        });
        let is_new = last.is_none_or(|last| last.view != *view);
        let Some(target) = &self.record.target else {
            return;
        };
        if self.reporting.is_some() || self.report_at > now || !(is_new || with_metadata) {
            return;
        }
        let metadata_at = last.filter(|_| !with_metadata).map(|last| last.metadata_at);
        let job = Job::Report {
            target: target.clone(),
            view: view.clone(),
            with_metadata,
        };
        actions.push(Action::Run(key.clone(), job));
        self.record.role = view.role;
        self.reporting = Some(Reported {
            view: view.clone(),
            metadata_at: metadata_at.unwrap_or(now),
        });
    }

    /// Removes the pane of an agent that is no longer shown. A running job ends first.
    fn discard(&mut self, key: &PaneKey, now: i64, actions: &mut Vec<Action>) {
        match self.stage {
            Stage::Unchecked { .. } | Stage::Waiting { .. } | Stage::Live { .. } => {
                self.remove(key, Then::Drop, now, actions);
            }
            Stage::RemoveFailed { retry_at, .. } if retry_at <= now => {
                self.remove(key, Then::Drop, now, actions);
            }
            Stage::Missing { .. } | Stage::Deferred { .. } => self.stage = Stage::Dismissed,
            _ => {}
        }
    }

    fn checked(&mut self, key: &PaneKey, found: Found, now: i64) -> Vec<Action> {
        let mut actions = Vec::new();
        match found {
            Found::Running => {
                actions.push(Action::Open(key.clone(), self.record.nonce.clone()));
                self.wait(now);
            }
            Found::Gone => self.remove(key, Then::Recreate, now, &mut actions),
        }
        actions
    }
}

#[cfg(test)]
mod tests;
