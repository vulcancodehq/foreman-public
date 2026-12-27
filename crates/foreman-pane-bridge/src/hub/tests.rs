use std::path::Path;
use std::sync::mpsc::{self, Receiver};

use foreman_ipc::{bind_unix_socket, ensure_private_dir_tree};
use tempfile::TempDir;

use super::*;
use crate::model::{AgentState, canonical_id};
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
fn a_stopped_hub_hangs_up() {
    let rig = Rig::new();
    let mut stream = rig.connect(BackendKind::Hc);
    rig.hub.stop();
    assert_eq!(frames(&mut stream).next(), None);
}
