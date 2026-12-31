use std::path::Path;
use std::sync::mpsc::{self, Receiver};

use foreman_ipc::{bind_unix_socket, ensure_private_dir_tree};
use tempfile::TempDir;

use super::*;
use crate::backend::Target;
use crate::fleet::{Action, Fleet, Job, Outcome};
use crate::model::{AgentRole, AgentState, AgentView, OscApp, canonical_id};
use crate::wire::StateUpdate;

struct Rig {
    hub: Hub,
    events: Receiver<HubEvent>,
    dir: TempDir,
}

fn coordinator(backend: BackendKind) -> PaneKey {
    let id = AgentId::coordinator("acme/app").unwrap();
    PaneKey { backend, id }
}

fn key(backend: BackendKind) -> PaneKey {
    let attempt = canonical_id("3f2504e0-4f89-41d3-9a0c-0305e82c3301").unwrap();
    let id = AgentId::lane(attempt);
    PaneKey { backend, id }
}

fn state(message: &str) -> StateUpdate {
    StateUpdate {
        app: OscApp::Foreman,
        state: AgentState::Working,
        kind: None,
        title: String::new(),
        message: message.to_owned(),
        progress: None,
    }
}

impl Rig {
    fn new() -> Self {
        let (sender, events) = mpsc::channel();
        let hub = Hub::start(move |event| drop(sender.send(event))).unwrap();
        let dir = tempfile::tempdir().unwrap();
        Self { hub, events, dir }
    }

    /// Opens a pane whose nonce is the name of its multiplexer.
    fn open(&self, backend: BackendKind) -> UnixStream {
        self.open_pane(key(backend))
    }

    fn open_pane(&self, key: PaneKey) -> UnixStream {
        let backend = key.backend;
        let dir = ensure_private_dir_tree(&self.dir.path().join("s")).unwrap();
        let path = dir.join(backend.as_str());
        let socket = bind_unix_socket(&path, 0o600, None, None).unwrap();
        let nonce = backend.as_str().to_owned();
        self.hub.open(key, nonce, socket);
        UnixStream::connect(&path).unwrap()
    }

    fn connect(&self, backend: BackendKind) -> UnixStream {
        let mut stream = self.open(backend);
        greet(&mut stream, backend, backend.as_str());
        let nonce = backend.as_str().to_owned();
        let key = key(backend);
        assert_eq!(self.events.recv(), Ok(HubEvent::Ready { key, nonce }));
        stream
    }
}

fn greet(stream: &mut UnixStream, backend: BackendKind, nonce: &str) {
    let hello = Hello {
        id: key(backend).id,
        nonce: nonce.to_owned(),
        pid: 1,
    };
    stream.write_all(&encode(&hello).unwrap()).unwrap();
}

fn frames(stream: &mut UnixStream) -> impl Iterator<Item = Frame> {
    std::iter::from_fn(|| foreman_ipc::read_json_frame_sync(stream, 1 << 20).unwrap())
}

#[test]
fn a_full_queue_keeps_the_latest_state_and_counts_lost_lines() {
    let mut queue = Queue::default();
    for n in 0..MAX_QUEUED_LINES + 44 {
        queue.push(LogLine::meta(n.to_string()));
        queue.state = Some(state(&n.to_string()));
        queue.is_state_new = true;
    }
    let line = |text: &str| Some(Frame::LogLine(LogLine::meta(text)));
    assert_eq!(queue.next(), Some(Frame::StateUpdate(state("299"))));
    assert_eq!(queue.next(), line("[44 lines dropped]"));
    assert_eq!(queue.next(), line("44"));
    assert_eq!(std::iter::from_fn(|| queue.next()).count(), 255);
}

#[test]
fn one_line_reaches_both_multiplexers_while_one_of_them_is_stuck() {
    let rig = Rig::new();
    let stuck = rig.connect(BackendKind::Hc);
    let mut quick = rig.connect(BackendKind::Herdr);
    rig.hub.show_state(&key(BackendKind::Herdr), state("a"));
    assert_eq!(
        frames(&mut quick).next(),
        Some(Frame::StateUpdate(state("a")))
    );
    let line = LogLine::meta("x".repeat(4096));
    for _ in 0..2_000 {
        rig.hub.show_line(&key(BackendKind::Hc).id, &line);
        let frame = frames(&mut quick).next();
        assert_eq!(frame, Some(Frame::LogLine(line.clone())));
    }
    let queued = lock(&rig.hub.shared.queues)[&key(BackendKind::Hc)]
        .lines
        .len();
    assert_eq!(queued, MAX_QUEUED_LINES);
    drop(stuck);
}

#[test]
fn a_coordinator_pane_starts_with_its_greeting_alone() {
    let line = |text: &str| LogLine::meta(text);
    for (backend, id) in [
        (BackendKind::Hc, coordinator(BackendKind::Hc).id),
        (BackendKind::Herdr, key(BackendKind::Herdr).id),
    ] {
        let rig = Rig::new();
        let key = PaneKey { backend, id };
        let nonce = backend.as_str().to_owned();
        let mut stream = rig.open_pane(key.clone());
        rig.hub.show_line(&key.id, &line("earlier"));
        let (id, pid) = (key.id.clone(), 1);
        let hello = Hello { id, nonce, pid };
        stream.write_all(&encode(&hello).unwrap()).unwrap();
        assert!(matches!(rig.events.recv(), Ok(HubEvent::Ready { .. })));
        rig.hub.show_in(&key, vec![line("status")]);
        let is_kept = !key.id.is_coordinator();
        let expected = is_kept.then(|| line("earlier")).into_iter();
        let expected: Vec<_> = expected
            .chain([line("status")])
            .map(Frame::LogLine)
            .collect();
        let shown: Vec<_> = frames(&mut stream).take(expected.len()).collect();
        assert_eq!(shown, expected);
    }
}

#[test]
fn a_follower_must_prove_its_nonce_and_is_told_to_end() {
    let hc = BackendKind::Hc;
    let rig = Rig::new();
    let mut stranger = rig.open(hc);
    greet(&mut stranger, hc, "wrong");
    assert_eq!(frames(&mut stranger).next(), None);
    let path = ensure_private_dir_tree(&rig.dir.path().join("s")).unwrap();
    let mut stream = UnixStream::connect(path.join(hc.as_str())).unwrap();
    greet(&mut stream, hc, hc.as_str());
    assert!(matches!(rig.events.recv(), Ok(HubEvent::Ready { .. })));
    assert!(!Path::exists(&path.join(hc.as_str())));

    rig.hub.close(key(hc));
    let last: Vec<_> = frames(&mut stream).take(2).collect();
    assert_eq!(last, [Frame::Clear, Frame::Shutdown]);
    drop(stream);

    drop(rig.connect(BackendKind::Herdr));
    let nonce = "herdr".to_owned();
    let key = key(BackendKind::Herdr);
    assert_eq!(rig.events.recv(), Ok(HubEvent::Gone { key, nonce }));
}

#[test]
fn a_connected_follower_keeps_the_pane_until_its_successor_is_promoted() {
    let hc = BackendKind::Hc;
    let rig = Rig::new();
    let mut old = rig.connect(hc);
    rig.hub.show_state(&key(hc), state("a"));
    let shows = |stream: &mut UnixStream, frame| assert_eq!(frames(stream).next(), Some(frame));
    shows(&mut old, Frame::StateUpdate(state("a")));

    let mut abandoned = rig.open(hc);
    rig.hub.abandon(key(hc));
    rig.hub.show_line(&key(hc).id, &LogLine::meta("1"));
    shows(&mut old, Frame::LogLine(LogLine::meta("1")));
    assert!(!matches!(
        foreman_ipc::read_json_frame_sync::<Frame, _>(&mut abandoned, 1 << 20),
        Ok(Some(_))
    ));

    let mut held = Vec::new();
    for (nonce, line) in [("hc", "2"), ("other", "3")] {
        let mut left = rig.open(hc);
        greet(&mut left, hc, hc.as_str());
        assert!(matches!(rig.events.recv(), Ok(HubEvent::Ready { .. })));
        if nonce == "hc" {
            drop(left);
            assert!(matches!(rig.events.recv(), Ok(HubEvent::Gone { .. })));
        } else {
            held.push(left);
        }
        rig.hub.promote(key(hc), nonce.to_owned());
        rig.hub.show_line(&key(hc).id, &LogLine::meta(line));
        shows(&mut old, Frame::LogLine(LogLine::meta(line)));
        rig.hub.abandon(key(hc));
    }

    let mut new = rig.open(hc);
    greet(&mut new, hc, hc.as_str());
    assert!(matches!(rig.events.recv(), Ok(HubEvent::Ready { .. })));
    rig.hub.show_line(&key(hc).id, &LogLine::meta("4"));
    shows(&mut old, Frame::LogLine(LogLine::meta("4")));
    rig.hub.promote(key(hc), hc.as_str().to_owned());
    assert_eq!(frames(&mut old).next(), None);
    rig.hub.show_line(&key(hc).id, &LogLine::meta("2"));
    shows(&mut new, Frame::StateUpdate(state("a")));
    shows(&mut new, Frame::LogLine(LogLine::meta("2")));
    drop(new);
    assert!(matches!(rig.events.recv(), Ok(HubEvent::Gone { .. })));
}

#[test]
fn a_new_primary_follower_gets_the_state_before_queued_lines() {
    let hc = BackendKind::Hc;
    for is_reconnecting in [false, true] {
        let rig = Rig::new();
        if is_reconnecting {
            let mut earlier = rig.connect(hc);
            rig.hub.show_state(&key(hc), state("a"));
            let shown = frames(&mut earlier).next();
            assert_eq!(shown, Some(Frame::StateUpdate(state("a"))));
            drop(earlier);
            assert!(matches!(rig.events.recv(), Ok(HubEvent::Gone { .. })));
            rig.hub.show_line(&key(hc).id, &LogLine::meta("1"));
        }
        let mut stream = rig.open(hc);
        if !is_reconnecting {
            rig.hub.show_line(&key(hc).id, &LogLine::meta("1"));
            rig.hub.show_state(&key(hc), state("a"));
        }
        greet(&mut stream, hc, hc.as_str());
        let line = Frame::LogLine(LogLine::meta("1"));
        for expected in [Frame::StateUpdate(state("a")), line] {
            assert_eq!(frames(&mut stream).next(), Some(expected));
        }
    }
}

struct Bridge {
    rig: Rig,
    fleet: Fleet,
    views: BTreeMap<AgentId, AgentView>,
    now: i64,
}

impl Bridge {
    fn new() -> Self {
        let rig = Rig::new();
        let sockets = ensure_private_dir_tree(&rig.dir.path().join("s")).unwrap();
        let id = key(BackendKind::Hc).id;
        let view = AgentView {
            id: id.clone(),
            repo: "acme/app".to_owned(),
            slug: "a".to_owned(),
            role: AgentRole::Lane,
            app: OscApp::Foreman,
            title: String::new(),
            state: AgentState::Working,
            kind: None,
            message: String::new(),
            progress: None,
            live: true,
        };
        let records = crate::store::PaneRecords::new();
        Self {
            fleet: Fleet::new(vec![BackendKind::Hc], "aa".to_owned(), sockets, records),
            views: BTreeMap::from([(id, view)]),
            now: 0,
            rig,
        }
    }

    fn advance(&mut self) -> Vec<Action> {
        self.now += 60_000;
        self.fleet.advance(&self.views, self.now)
    }

    fn outcome(&mut self, outcome: Outcome) {
        let key = key(BackendKind::Hc);
        let actions = self.fleet.on_outcome(&key, outcome, true, self.now);
        self.apply(actions);
    }

    fn apply(&self, actions: Vec<Action>) {
        for action in actions {
            match action {
                Action::Open(key, nonce) => {
                    let sockets = self.rig.dir.path().canonicalize().unwrap().join("s");
                    let path = crate::fleet::socket_path(&sockets, &nonce);
                    let socket = bind_unix_socket(&path, 0o600, None, None).unwrap();
                    self.rig.hub.open(key, nonce, socket);
                }
                Action::Close(key) => self.rig.hub.close(key),
                Action::Promote(key, nonce) => self.rig.hub.promote(key, nonce),
                Action::Abandon(key) => self.rig.hub.abandon(key),
                Action::Present(key, state) => self.rig.hub.show_state(&key, state),
                _ => {}
            }
        }
    }

    fn hub_event(&mut self, is_ready: bool, nonce: &str) -> Vec<Action> {
        let event = self.rig.events.recv().unwrap();
        let (key, nonce) = (key(BackendKind::Hc), nonce.to_owned());
        let expected = if is_ready {
            HubEvent::Ready { key, nonce }
        } else {
            HubEvent::Gone { key, nonce }
        };
        assert_eq!(event, expected);
        self.fleet.on_hub(event, true, self.now)
    }

    fn open(&mut self) -> (UnixStream, String) {
        let actions = self.advance();
        let launch = actions.iter().find_map(|action| match action {
            Action::Run(_, Job::Create(launch) | Job::Replace(launch)) => Some(launch.clone()),
            _ => None,
        });
        let launch = launch.unwrap();
        self.apply(actions);
        let mut stream = UnixStream::connect(&launch.socket).unwrap();
        greet(&mut stream, BackendKind::Hc, &launch.nonce);
        self.hub_event(true, &launch.nonce);
        (stream, launch.nonce)
    }
}

fn terminal(address: &str) -> Target {
    let address = address.to_owned();
    Target::Hc { address }
}

#[test]
fn a_successor_outlives_the_old_follower_until_the_fleet_has_decided() {
    for (is_committed, successor_leaves) in [(true, false), (false, false), (true, true)] {
        let mut bridge = Bridge::new();
        let (old, old_nonce) = bridge.open();
        bridge.outcome(Outcome::Created(terminal("t1")));
        bridge.outcome(Outcome::Started);
        let actions = bridge.advance();
        bridge.apply(actions);
        bridge.outcome(Outcome::Located { is_misplaced: true });
        let (mut new, nonce) = bridge.open();
        assert_ne!(nonce, old_nonce);
        let replaced = Outcome::Replaced {
            nonce: nonce.clone(),
            target: Some(terminal("t2")),
        };
        let mut promotion = Vec::new();
        if is_committed {
            bridge.outcome(replaced.clone());
            promotion = bridge.advance();
            let promote = Action::Promote(key(BackendKind::Hc), nonce.clone());
            assert!(promotion.contains(&promote));
        }

        drop(old);
        let mut recovery = bridge.hub_event(false, &old_nonce);
        assert_eq!(recovery.is_empty(), is_committed);
        new.set_nonblocking(true).unwrap();
        let waiting = new.read(&mut [0]).unwrap_err();
        assert_eq!(waiting.kind(), io::ErrorKind::WouldBlock);
        new.set_nonblocking(false).unwrap();

        if successor_leaves {
            drop(new);
            recovery = bridge.hub_event(false, &nonce);
            bridge.apply(promotion);
        } else {
            bridge.apply(promotion);
            if is_committed {
                let line = LogLine::meta("after");
                bridge.rig.hub.show_line(&key(BackendKind::Hc).id, &line);
                let first = frames(&mut new).next();
                assert!(matches!(first, Some(Frame::StateUpdate(_))));
                assert_eq!(frames(&mut new).next(), Some(Frame::LogLine(line)));
                drop(new);
                recovery = bridge.hub_event(false, &nonce);
            } else {
                bridge.apply(std::mem::take(&mut recovery));
                assert_eq!(frames(&mut new).next(), None);
                bridge.outcome(replaced);
            }
        }
        bridge.apply(recovery);
        bridge.outcome(Outcome::Removed);
        let (_again, latest) = bridge.open();
        assert!(latest != nonce && latest != old_nonce);
        assert!(bridge.rig.events.try_recv().is_err());
    }
}

#[test]
fn a_connected_successor_that_another_one_displaces_is_reported() {
    let hc = BackendKind::Hc;
    let rig = Rig::new();
    let _current = rig.connect(hc);
    let _displaced = rig.connect(hc);
    let _next = rig.open(hc);
    let (key, nonce) = (key(hc), hc.as_str().to_owned());
    assert_eq!(rig.events.recv(), Ok(HubEvent::Gone { key, nonce }));
}

#[test]
fn a_stopped_hub_hangs_up() {
    let rig = Rig::new();
    let mut stream = rig.connect(BackendKind::Hc);
    rig.hub.stop();
    assert_eq!(frames(&mut stream).next(), None);
}
