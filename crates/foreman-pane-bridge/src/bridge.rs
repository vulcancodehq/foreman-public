//! Joins the source, the observer, the fleet and the multiplexers. One thread decides; the
//! others only wait for programs and sockets.

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::io::{self, PipeReader, Read as _};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use foreman_ipc::{IpcError, bind_unix_socket};

use crate::backend::{BackendError, BackendKind, Created, PaneBackend};
use crate::fleet::{Action, Fleet, Job, Outcome, socket_path};
use crate::hub::{Hub, HubEvent, PaneKey};
use crate::model::{AgentId, CoordinatorHealth, SidecarKind};
use crate::observer::{Effect, Input, Observer, ObserverConfig, TranscriptAnswer};
use crate::process::{Stream, wait_until};
use crate::source::{ForemanSource, Query, SourceError};
use crate::store::{Scope, Store, StoreError};

const TICK: Duration = Duration::from_secs(1);
const MESSAGES: usize = 1024;
const BATCH: usize = 256;
const STOP_GRACE: Duration = Duration::from_secs(5);
const MAX_HEALTH_BYTES: usize = 64 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum BridgeError {
    #[error("{0}")]
    Store(#[from] StoreError),
    #[error("{0}")]
    Io(#[from] io::Error),
    #[error("{0}")]
    Ipc(#[from] IpcError),
}

pub struct BridgeConfig {
    pub state_dir: PathBuf,
    pub scope: Scope,
    pub observer: ObserverConfig,
    /// Read in place of the health answer of the source.
    pub health_file: Option<PathBuf>,
}

enum Message {
    Observer(Input),
    Hub(HubEvent),
    Outcome(PaneKey, Outcome),
    Stop,
}

enum Work {
    Sweep(Vec<(AgentId, String)>),
    Pane(PaneKey, Box<Job>),
}

struct Worker {
    kind: BackendKind,
    work: Sender<Work>,
    thread: JoinHandle<()>,
}

/// Names the owner of a pane by the state directory and the machine (FNV-1a), so that the panes of
/// a lost state file are still recognized.
pub fn owner_tag(state_dir: &std::path::Path, scope: &Scope) -> String {
    let text = format!("{}\0{}", state_dir.display(), scope.machine);
    let hash = text.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    });
    format!("{hash:016x}")
}

fn now_ms() -> i64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.map_or(0, |now| i64::try_from(now.as_millis()).unwrap_or(i64::MAX))
}

fn warn(what: &str, error: &dyn std::fmt::Display) {
    eprintln!("foreman-pane-bridge: {what}: {error}");
}

#[derive(Default)]
struct Failures(BTreeMap<(&'static str, String), String>);

impl Failures {
    fn check<T>(
        &mut self,
        (what, whom): (&'static str, &str),
        result: Result<T, impl std::fmt::Display>,
        warn: &mut impl FnMut(&str, &dyn std::fmt::Display),
    ) -> Option<T> {
        let key = (what, whom.to_owned());
        match result {
            Ok(value) => {
                self.0.remove(&key);
                Some(value)
            }
            Err(error) => {
                let error = error.to_string();
                if self.0.get(&key) != Some(&error) {
                    warn(what, &error);
                    self.0.insert(key, error);
                }
                None
            }
        }
    }
}

/// Runs until `stop` becomes readable. `backends` gets the tag that marks the panes as ours.
pub fn run(
    config: BridgeConfig,
    source: Arc<dyn ForemanSource>,
    backends: impl FnOnce(&str) -> Vec<(BackendKind, Box<dyn PaneBackend>)>,
    mut stop: PipeReader,
) -> Result<(), BridgeError> {
    let (store, state) = Store::open(&config.state_dir, config.scope.clone())?;
    let owner = owner_tag(store.path(), &config.scope);
    let sockets = store.path().join("s");
    match fs::remove_dir_all(&sockets) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
        _ => {}
    }
    foreman_ipc::ensure_private_dir(&sockets)?;

    let (sender, receiver) = mpsc::sync_channel(MESSAGES);
    let stopper = sender.clone();
    thread::Builder::new()
        .name("signals".to_owned())
        .spawn(move || {
            let _ = stop.read(&mut [0]);
            let _ = stopper.send(Message::Stop);
        })?;
    let hub_sender = sender.clone();
    let hub = Hub::start(move |event| {
        let _ = hub_sender.send(Message::Hub(event));
    })?;
    let backends = backends(&owner);
    let kinds = backends.iter().map(|(kind, _)| *kind).collect();
    let workers = backends
        .into_iter()
        .map(|(kind, backend)| worker(kind, backend, sender.clone()))
        .collect::<io::Result<_>>()?;
    let answer = answerer(Arc::clone(&source), config.health_file, warn);
    let queries = querier("queries", sender.clone(), answer)?;
    let answer = sidecar_answerer(Arc::clone(&source));
    let sidecar_queries = querier("sidecars", sender.clone(), answer)?;
    Bridge {
        observer: Observer::new(config.observer, state.ledger),
        fleet: Fleet::new(kinds, owner, sockets.clone(), state.panes),
        store,
        hub,
        workers,
        queries,
        sidecar_queries,
        source,
        sockets,
        sender,
        events: None,
        logs: BTreeMap::new(),
        retired: Vec::new(),
        local: VecDeque::new(),
    }
    .serve(receiver)
}

struct Bridge {
    observer: Observer,
    fleet: Fleet,
    store: Store,
    hub: Hub,
    workers: Vec<Worker>,
    queries: Sender<Query>,
    /// A slow sidecar delays no lane.
    sidecar_queries: Sender<Query>,
    source: Arc<dyn ForemanSource>,
    sockets: PathBuf,
    sender: SyncSender<Message>,
    events: Option<Stream>,
    logs: BTreeMap<u64, Stream>,
    /// Cancelled readers whose programs are still ending.
    retired: Vec<Stream>,
    /// Failures of this thread, which must not wait for its own queue.
    local: VecDeque<Input>,
}

impl Bridge {
    fn serve(mut self, receiver: Receiver<Message>) -> Result<(), BridgeError> {
        self.step(Vec::new())?;
        loop {
            let mut messages = Vec::new();
            if self.local.is_empty() {
                match receiver.recv_timeout(TICK) {
                    Ok(message) => messages.push(message),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
            messages.extend(receiver.try_iter().take(BATCH));
            if messages
                .iter()
                .any(|message| matches!(message, Message::Stop))
            {
                break;
            }
            self.step(messages)?;
        }
        drop(receiver);
        self.stop();
        Ok(())
    }

    /// Applies messages, saves what they changed, and only then acts on the outside.
    fn step(&mut self, messages: Vec<Message>) -> Result<(), BridgeError> {
        let now = now_ms();
        let mut effects = Vec::new();
        let mut actions = Vec::new();
        let mut greetings = Vec::new();
        for input in std::mem::take(&mut self.local) {
            effects.extend(self.observer.handle(input, now));
        }
        for message in messages {
            match message {
                Message::Observer(input) => effects.extend(self.observer.handle(input, now)),
                Message::Outcome(key, outcome) => {
                    let views = self.observer.views(now);
                    let is_live = views.get(&key.id).is_some_and(|view| view.live);
                    actions.extend(self.fleet.on_outcome(&key, outcome, is_live, now));
                }
                Message::Hub(event) => {
                    let (HubEvent::Ready { key, .. } | HubEvent::Gone { key, .. }) = &event;
                    if let HubEvent::Ready { key, .. } = &event {
                        greetings.push((key.clone(), self.observer.greeting(&key.id, now)));
                    }
                    let views = self.observer.views(now);
                    let is_live = views.get(&key.id).is_some_and(|view| view.live);
                    actions.extend(self.fleet.on_hub(event, is_live, now));
                }
                Message::Stop => {}
            }
        }
        effects.extend(self.observer.handle(Input::Tick, now));
        if !self.observer.awaits_coordinator() {
            actions.extend(self.fleet.advance(&self.observer.views(now), now));
        }
        self.store
            .save(self.observer.ledger(), &self.fleet.records())?;
        for action in actions {
            self.act(action);
        }
        for (key, lines) in greetings {
            self.hub.show_in(&key, lines);
        }
        for effect in effects {
            self.apply(effect);
        }
        self.retired.retain(|stream| !stream.is_over());
        Ok(())
    }

    fn act(&mut self, action: Action) {
        match action {
            Action::Open(key, nonce) => {
                let path = socket_path(&self.sockets, &nonce);
                match bind_unix_socket(&path, 0o600, None, None) {
                    Ok(socket) => self.hub.open(key, nonce, socket),
                    Err(error) => warn("cannot listen for a follower", &error),
                }
                let _ = fs::remove_file(path.with_added_extension("lock"));
            }
            Action::Close(key) => self.hub.close(key),
            Action::Promote(key, nonce) => self.hub.promote(key, nonce),
            Action::Abandon(key) => self.hub.abandon(key),
            Action::Present(key, state) => self.hub.show_state(&key, state),
            Action::Run(key, job) => self.work(key.backend, Work::Pane(key, Box::new(job))),
            Action::Sweep(kind, keep) => self.work(kind, Work::Sweep(keep)),
            Action::Dismissed(id) => self.local.push_back(Input::Dismissed(id)),
        }
    }

    fn work(&self, kind: BackendKind, work: Work) {
        if let Some(worker) = self.workers.iter().find(|worker| worker.kind == kind) {
            let _ = worker.work.send(work);
        }
    }

    fn apply(&mut self, effect: Effect) {
        match effect {
            Effect::Ask(query) => {
                let queries = match query {
                    Query::Sidecars { .. } | Query::Transcript { .. } => &self.sidecar_queries,
                    _ => &self.queries,
                };
                let _ = queries.send(query);
            }
            Effect::Subscribe { token, since } => {
                let (events, ends) = (self.sender.clone(), self.sender.clone());
                let stream = self.source.subscribe_events(
                    since,
                    Box::new(move |event| {
                        let input = Input::Event(token, event);
                        let sent = events.send(Message::Observer(input));
                        sent.map_err(|_| io::ErrorKind::BrokenPipe.into())
                    }),
                    Box::new(move |_| {
                        let _ = ends.send(Message::Observer(Input::EventsEnded(token)));
                    }),
                );
                if let Err(error) = &stream {
                    warn("cannot read events", error);
                    self.local.push_back(Input::EventsEnded(token));
                }
                let earlier = std::mem::replace(&mut self.events, stream.ok());
                self.retired.extend(earlier.map(cancelled));
            }
            Effect::Follow {
                token,
                repo,
                attempt,
            } => {
                let (records, ends) = (self.sender.clone(), self.sender.clone());
                let stream = self.source.follow_lane(
                    &repo,
                    attempt,
                    Box::new(move |record| {
                        let input = Input::Log(token, record);
                        let sent = records.send(Message::Observer(input));
                        sent.map_err(|_| io::ErrorKind::BrokenPipe.into())
                    }),
                    Box::new(move |end| {
                        let _ = ends.send(Message::Observer(Input::LogEnded(token, end)));
                    }),
                );
                match stream {
                    Ok(stream) => drop(self.logs.insert(token, stream)),
                    Err(error) => {
                        warn("cannot read a lane log", &error);
                        let end = crate::source::LogEnd::Ended;
                        self.local.push_back(Input::LogEnded(token, end));
                    }
                }
                self.logs.retain(|_, stream| !stream.is_over());
            }
            Effect::Unfollow { token } => {
                self.retired.extend(self.logs.remove(&token).map(cancelled));
            }
            Effect::Show(id, line) => self.hub.show_line(&id, &line),
        }
    }

    /// Takes back reported states, then hangs up on the followers and ends every program.
    fn stop(mut self) {
        for (key, job) in self.fleet.release() {
            self.work(key.backend, Work::Pane(key, Box::new(job)));
        }
        let threads: Vec<_> = self.workers.into_iter().map(|w| w.thread).collect();
        wait_until(STOP_GRACE, || threads.iter().all(JoinHandle::is_finished));
        self.hub.stop();
        self.retired
            .extend(self.events.into_iter().chain(self.logs.into_values()));
        self.retired.iter_mut().for_each(Stream::cancel);
        wait_until(STOP_GRACE, || self.retired.iter().all(Stream::is_over));
    }
}

fn cancelled(mut stream: Stream) -> Stream {
    stream.cancel();
    stream
}

/// Answers one query after the other, so that a slow source is not asked twice at once.
fn querier(
    name: &str,
    sender: SyncSender<Message>,
    mut answer: impl FnMut(Query) -> Option<Input> + Send + 'static,
) -> io::Result<Sender<Query>> {
    let (queries, asked) = mpsc::channel();
    thread::Builder::new()
        .name(name.to_owned())
        .spawn(move || {
            for input in asked.into_iter().filter_map(&mut answer) {
                if sender.send(Message::Observer(input)).is_err() {
                    return;
                }
            }
        })?;
    Ok(queries)
}

fn answerer(
    source: Arc<dyn ForemanSource>,
    health_file: Option<PathBuf>,
    mut warn: impl FnMut(&str, &dyn std::fmt::Display),
) -> impl FnMut(Query) -> Option<Input> {
    let mut failures = Failures::default();
    move |query| {
        Some(match query {
            Query::Status => {
                Input::Status(failures.check(("no status", ""), source.status(), &mut warn))
            }
            Query::Lanes(repo) => {
                let lanes = source.lanes(&repo);
                let lanes = failures.check(("no lanes", &repo), lanes, &mut warn);
                Input::Lanes(repo, lanes)
            }
            Query::Health => {
                let health = match &health_file {
                    Some(path) => read_health(path),
                    None => source.coordinator_health(),
                };
                Input::Health(failures.check(("no coordinator health", ""), health, &mut warn))
            }
            _ => return None,
        })
    }
}

/// Reports a failure only if it differs from the last one, because sidecars are asked often.
fn sidecar_answerer(source: Arc<dyn ForemanSource>) -> impl FnMut(Query) -> Option<Input> {
    let mut last_listing = Vec::new();
    let mut last_transcript = String::new();
    move |query| match query {
        Query::Sidecars { repo } => {
            let (snapshot, failures) = match source.sidecars(repo.as_deref()) {
                Ok(mut snapshot) => {
                    let failures = std::mem::take(&mut snapshot.failures);
                    (Some(snapshot), failures)
                }
                Err(error) => (None, vec![error.to_string()]),
            };
            if failures != last_listing {
                for failure in &failures {
                    warn("no reviews or assessments", failure);
                }
                last_listing = failures;
            }
            Some(Input::Sidecars(snapshot))
        }
        Query::Transcript { kind, id, cursor } => {
            let agent = match kind {
                SidecarKind::Review => AgentId::review(id),
                SidecarKind::Qa => AgentId::qa(id),
            };
            let answer = match source.sidecar_transcript(kind, id, cursor.as_deref()) {
                Ok(page) => TranscriptAnswer::Page(page),
                Err(SourceError::Refused) => TranscriptAnswer::Refused,
                Err(SourceError::Absent) => TranscriptAnswer::Failed,
                Err(error) => {
                    let error = error.to_string();
                    if error != last_transcript {
                        warn("cannot read a transcript", &error);
                        last_transcript = error;
                    }
                    TranscriptAnswer::Failed
                }
            };
            Some(Input::Transcript(agent, answer))
        }
        _ => None,
    }
}

/// Opens the path again each time, because every report replaces the file.
fn read_health(path: &std::path::Path) -> Result<CoordinatorHealth, SourceError> {
    let bytes = foreman_ipc::read_regular_file_bounded_nofollow(path, MAX_HEALTH_BYTES)
        .map_err(io::Error::other)?;
    serde_json::from_slice(&bytes).map_err(|_| SourceError::Invalid)
}

fn worker(
    kind: BackendKind,
    backend: Box<dyn PaneBackend>,
    sender: SyncSender<Message>,
) -> io::Result<Worker> {
    let (work, jobs) = mpsc::channel();
    let thread = thread::Builder::new()
        .name(kind.as_str().to_owned())
        .spawn(move || {
            let mut failures = Failures::default();
            for work in jobs {
                match work {
                    Work::Sweep(keep) => {
                        if let Err(error) = backend.sweep(&keep) {
                            warn("cannot clean up earlier panes", &error);
                        }
                    }
                    Work::Pane(key, job) => {
                        let outcome = perform(&*backend, &key.id, *job, &mut failures);
                        let outcome = outcome.unwrap_or_else(|error| {
                            warn(key.id.as_str(), &error);
                            Outcome::Failed
                        });
                        let _ = sender.send(Message::Outcome(key, outcome));
                    }
                }
            }
        })?;
    Ok(Worker { kind, work, thread })
}

fn perform(
    backend: &dyn PaneBackend,
    id: &AgentId,
    job: Job,
    failures: &mut Failures,
) -> Result<Outcome, BackendError> {
    Ok(match job {
        Job::Check(target, nonce) => Outcome::Checked(backend.check(&target, id, &nonce)?),
        Job::Locate(target, nonce, repo) => {
            let found = backend.is_misplaced(&target, id, &nonce, &repo);
            let whom = ("cannot look for the parent of a pane", id.as_str());
            let is_misplaced = failures.check(whom, found, &mut warn).unwrap_or(false);
            Outcome::Located { is_misplaced }
        }
        Job::Retire(target, nonce, role) => {
            let retired = backend.remove(&target, id, &nonce, role);
            let whom = ("cannot remove a replaced pane", id.as_str());
            match failures.check(whom, retired, &mut warn) {
                Some(()) => Outcome::Retired,
                None => Outcome::RetireFailed,
            }
        }
        Job::Create(launch) => match backend.create(&launch) {
            Err(error) if error.is_ambiguous() => {
                warn(id.as_str(), &error);
                Outcome::MaybeCreated
            }
            Ok(Created::Opened(target)) => Outcome::Created(target),
            Ok(Created::Deferred) => Outcome::Deferred,
            Err(error) => return Err(error),
        },
        Job::Replace(launch) => {
            let created = backend.create(&launch).unwrap_or_else(|error| {
                warn(id.as_str(), &error);
                Created::Deferred
            });
            Outcome::Replaced {
                nonce: launch.nonce,
                target: match created {
                    Created::Opened(target) => Some(target),
                    Created::Deferred => None,
                },
            }
        }
        Job::Start(target, launch) => {
            backend.start(&target, &launch)?;
            Outcome::Started
        }
        Job::Report {
            target,
            view,
            with_metadata,
        } => {
            backend.report(&target, &view, with_metadata)?;
            Outcome::Reported
        }
        Job::Release(target, role) => {
            backend.release(&target, role)?;
            Outcome::Reported
        }
        Job::Remove(target, nonce, role) => {
            backend.remove(&target, id, &nonce, role)?;
            Outcome::Removed
        }
    })
}

#[cfg(test)]
mod tests;
