//! One thread that serves the followers of all panes. Every pane has its own bounded queue, so a
//! slow terminal delays neither another pane nor the readers of Foreman.

use std::collections::{BTreeMap, VecDeque};
use std::io::{self, PipeReader, PipeWriter, Read as _, Write as _, pipe};
use std::os::fd::AsFd as _;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;

use foreman_ipc::{BoundUnixSocket, current_euid, verify_peer_uid_std};
use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};

use crate::backend::BackendKind;
use crate::model::{AgentId, LogLine};
use crate::wire::{Decoder, Frame, Hello, StateUpdate, encode};

const MAX_QUEUED_LINES: usize = 256;
/// Frames for one pane before the others get a turn.
const FRAMES_PER_TURN: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PaneKey {
    pub backend: BackendKind,
    pub id: AgentId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HubEvent {
    /// The follower of this pane is connected and proved its nonce. The pane of a coordinator then
    /// has no queued lines left, because it is about to get its whole status.
    Ready { key: PaneKey, nonce: String },
    /// The follower left without being told to.
    Gone { key: PaneKey, nonce: String },
}

/// What a pane still has to show. Only the latest state counts, and old lines give way.
#[derive(Debug, Default)]
struct Queue {
    state: Option<StateUpdate>,
    is_state_new: bool,
    lines: VecDeque<LogLine>,
    dropped: u64,
}

impl Queue {
    fn push(&mut self, line: LogLine) {
        self.lines.push_back(line);
        if self.lines.len() > MAX_QUEUED_LINES {
            self.lines.pop_front();
            self.dropped += 1;
        }
    }

    fn next(&mut self) -> Option<Frame> {
        if std::mem::take(&mut self.is_state_new)
            && let Some(state) = &self.state
        {
            return Some(Frame::StateUpdate(state.clone()));
        }
        let dropped = std::mem::take(&mut self.dropped);
        if dropped > 0 {
            let line = LogLine::meta(format!("[{dropped} lines dropped]"));
            return Some(Frame::LogLine(line));
        }
        self.lines.pop_front().map(Frame::LogLine)
    }
}

enum Command {
    Open {
        key: PaneKey,
        nonce: String,
        socket: BoundUnixSocket,
    },
    Close(PaneKey),
    Promote(PaneKey, String),
    Abandon(PaneKey),
    Stop,
}

struct Shared {
    queues: Mutex<BTreeMap<PaneKey, Queue>>,
    commands: Mutex<Vec<Command>>,
    is_woken: AtomicBool,
    wake: PipeWriter,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shared {
    fn wake(&self) {
        if !self.is_woken.swap(true, Ordering::AcqRel) {
            let _ = (&self.wake).write_all(b"!");
        }
    }
}

pub struct Hub {
    shared: Arc<Shared>,
    thread: thread::JoinHandle<()>,
}

impl Hub {
    pub fn start(on_event: impl FnMut(HubEvent) + Send + 'static) -> io::Result<Self> {
        let (woken, wake) = pipe()?;
        let shared = Arc::new(Shared {
            queues: Mutex::default(),
            commands: Mutex::default(),
            is_woken: AtomicBool::new(false),
            wake,
        });
        let server = Server {
            shared: Arc::clone(&shared),
            woken,
            panes: BTreeMap::new(),
            on_event,
        };
        let thread = thread::Builder::new()
            .name("hub".to_owned())
            .spawn(move || server.serve())?;
        Ok(Self { shared, thread })
    }

    /// Lets the follower with `nonce` connect to `socket`. A follower that is connected already
    /// keeps the pane until [`Self::promote`].
    pub fn open(&self, key: PaneKey, nonce: String, socket: BoundUnixSocket) {
        lock(&self.shared.queues).entry(key.clone()).or_default();
        self.command(Command::Open { key, nonce, socket });
    }

    /// Tells the follower to end. Lines that it did not get yet are lost.
    pub fn close(&self, key: PaneKey) {
        lock(&self.shared.queues).remove(&key);
        self.command(Command::Close(key));
    }

    /// Hands the pane to the connected follower with `nonce`, and hangs up on the earlier one.
    pub fn promote(&self, key: PaneKey, nonce: String) {
        self.command(Command::Promote(key, nonce));
    }

    /// Hangs up on a follower that was to take over.
    pub fn abandon(&self, key: PaneKey) {
        self.command(Command::Abandon(key));
    }

    pub fn show_state(&self, key: &PaneKey, state: StateUpdate) {
        if let Some(queue) = lock(&self.shared.queues).get_mut(key)
            && queue.state.as_ref() != Some(&state)
        {
            queue.state = Some(state);
            queue.is_state_new = true;
        }
        self.shared.wake();
    }

    /// Queues a line for the pane of `id` in every multiplexer.
    pub fn show_line(&self, id: &AgentId, line: &LogLine) {
        for (key, queue) in lock(&self.shared.queues).iter_mut() {
            if key.id == *id {
                queue.push(line.clone());
            }
        }
        self.shared.wake();
    }

    /// Queues lines for one pane only.
    pub fn show_in(&self, key: &PaneKey, lines: Vec<LogLine>) {
        if let Some(queue) = lock(&self.shared.queues).get_mut(key) {
            lines.into_iter().for_each(|line| queue.push(line));
        }
        self.shared.wake();
    }

    /// Hangs up on all followers, which then end.
    pub fn stop(self) {
        self.command(Command::Stop);
        let _ = self.thread.join();
    }

    fn command(&self, command: Command) {
        lock(&self.shared.commands).push(command);
        self.shared.wake();
    }
}

struct Follower {
    stream: UnixStream,
    is_ready: bool,
    input: Decoder,
    output: Vec<u8>,
    written: usize,
}

struct Pane {
    nonce: String,
    /// Closed once the follower is connected.
    socket: Option<BoundUnixSocket>,
    follower: Option<Follower>,
    is_closing: bool,
    successor: Option<Box<Pane>>,
}

struct Server<F> {
    shared: Arc<Shared>,
    woken: PipeReader,
    panes: BTreeMap<PaneKey, Pane>,
    on_event: F,
}

impl<F: FnMut(HubEvent)> Server<F> {
    fn serve(mut self) {
        loop {
            if !self.take_commands() {
                return;
            }
            let shared = Arc::clone(&self.shared);
            let mut is_busy = false;
            self.panes.retain(|key, pane| {
                let turn = pane.send(|| lock(&shared.queues).get_mut(key).and_then(Queue::next));
                is_busy |= matches!(turn, Ok(true));
                pane.is_kept(turn.is_ok())
            });
            let Ok(ready) = self.wait(is_busy) else {
                return;
            };
            for (key, is_successor) in ready {
                self.receive(&key, is_successor);
            }
        }
    }

    fn take_commands(&mut self) -> bool {
        self.shared.is_woken.store(false, Ordering::Release);
        let commands = std::mem::take(&mut *lock(&self.shared.commands));
        for command in commands {
            match command {
                Command::Open { key, nonce, socket } => {
                    let pane = Pane {
                        nonce,
                        socket: Some(socket),
                        follower: None,
                        is_closing: false,
                        successor: None,
                    };
                    let displaced = match self.panes.get_mut(&key) {
                        Some(current) if current.is_connected() => {
                            current.successor.replace(Box::new(pane))
                        }
                        _ => {
                            if let Some(queue) = lock(&self.shared.queues).get_mut(&key) {
                                queue.is_state_new = true;
                            }
                            let earlier = self.panes.insert(key.clone(), pane);
                            earlier.and_then(|pane| pane.successor)
                        }
                    };
                    if let Some(lost) = displaced.filter(|pane| pane.is_connected()) {
                        let nonce = lost.nonce;
                        (self.on_event)(HubEvent::Gone { key, nonce });
                    }
                }
                Command::Close(key) => {
                    if let Some(pane) = self.panes.get_mut(&key) {
                        pane.close();
                    }
                }
                Command::Promote(key, nonce) => {
                    if let Some(pane) = self.panes.get_mut(&key)
                        && let Some(successor) = pane
                            .successor
                            .take_if(|next| next.nonce == nonce && next.is_connected())
                    {
                        *pane = *successor;
                        if let Some(queue) = lock(&self.shared.queues).get_mut(&key) {
                            queue.is_state_new = true;
                        }
                    }
                }
                Command::Abandon(key) => {
                    if let Some(pane) = self.panes.get_mut(&key) {
                        pane.successor = None;
                    }
                }
                Command::Stop => return false,
            }
        }
        true
    }

    /// Waits for a wake-up or a socket, and returns the panes with something to read.
    fn wait(&mut self, is_busy: bool) -> Result<Vec<(PaneKey, bool)>, Errno> {
        let mut fds = vec![PollFd::new(self.woken.as_fd(), PollFlags::POLLIN)];
        let mut keys = Vec::new();
        for (key, pane) in &self.panes {
            let successor = pane.successor.as_deref();
            for (pane, is_successor) in [(Some(pane), false), (successor, true)] {
                if let Some(fd) = pane.and_then(Pane::poll_fd) {
                    fds.push(fd);
                    keys.push((key, is_successor));
                }
            }
        }
        let timeout = if is_busy {
            PollTimeout::ZERO
        } else {
            PollTimeout::NONE
        };
        match poll(&mut fds, timeout) {
            Ok(_) => {}
            Err(Errno::EINTR) => return Ok(Vec::new()),
            Err(error) => return Err(error),
        }
        let readable = PollFlags::POLLIN | PollFlags::POLLHUP | PollFlags::POLLERR;
        let has_input = |fd: &PollFd<'_>| fd.revents().is_some_and(|e| e.intersects(readable));
        let ready = fds[1..].iter().zip(keys);
        let ready = ready
            .filter(|(fd, _)| has_input(fd))
            .map(|(_, (key, is_successor))| (key.clone(), is_successor))
            .collect();
        if has_input(&fds[0]) {
            let _ = (&self.woken).read(&mut [0; 64]);
        }
        Ok(ready)
    }

    fn receive(&mut self, key: &PaneKey, is_successor: bool) {
        let Some(current) = self.panes.get_mut(key) else {
            return;
        };
        let pane = if is_successor {
            current.successor.as_deref_mut()
        } else {
            Some(&mut *current)
        };
        let Some(pane) = pane else { return };
        let nonce = pane.nonce.clone();
        let key = key.clone();
        match pane.receive(&key.id) {
            Received::Nothing => {}
            Received::Hello => {
                if key.id.is_coordinator()
                    && let Some(queue) = lock(&self.shared.queues).get_mut(&key)
                {
                    queue.lines.clear();
                    queue.dropped = 0;
                }
                (self.on_event)(HubEvent::Ready { key, nonce });
            }
            Received::End => {
                let was_told = pane.is_closing;
                if is_successor {
                    current.successor = None;
                } else {
                    current.follower = None;
                }
                if current.follower.is_none() && current.successor.is_none() {
                    self.panes.remove(&key);
                }
                if !was_told {
                    (self.on_event)(HubEvent::Gone { key, nonce });
                }
            }
        }
    }
}

enum Received {
    Nothing,
    Hello,
    End,
}

impl Pane {
    fn is_connected(&self) -> bool {
        !self.is_closing && self.follower.as_ref().is_some_and(|f| f.is_ready)
    }

    fn poll_fd(&self) -> Option<PollFd<'_>> {
        if let Some(follower) = &self.follower {
            let mut flags = PollFlags::POLLIN;
            flags.set(PollFlags::POLLOUT, !follower.output.is_empty());
            return Some(PollFd::new(follower.stream.as_fd(), flags));
        }
        let socket = self.socket.as_ref()?;
        Some(PollFd::new(socket.listener().as_fd(), PollFlags::POLLIN))
    }

    fn close(&mut self) {
        self.successor = None;
        self.is_closing = true;
        self.socket = None;
        self.follower = self.follower.take().filter(|follower| follower.is_ready);
        if let Some(follower) = &mut self.follower {
            for frame in [Frame::Clear, Frame::Shutdown] {
                follower.output.extend(encode(&frame).unwrap_or_default());
            }
        }
    }

    /// Keeps a pane until its follower is told to end. A failed write shows up as an end of input.
    fn is_kept(&self, is_writable: bool) -> bool {
        !self.is_closing || (is_writable && self.follower.is_some())
    }

    /// Writes until the socket is full or the turn is over. Tells whether more could follow.
    fn send(&mut self, mut next: impl FnMut() -> Option<Frame>) -> io::Result<bool> {
        let is_closing = self.is_closing;
        let Some(follower) = self.follower.as_mut().filter(|f| f.is_ready) else {
            return Ok(false);
        };
        for _ in 0..FRAMES_PER_TURN {
            if follower.output.is_empty() {
                let frame = if is_closing { None } else { next() };
                let Some(frame) = frame else {
                    return Ok(false);
                };
                follower.output = encode(&frame).unwrap_or_default();
            }
            if !follower.write()? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn receive(&mut self, id: &AgentId) -> Received {
        let Some(follower) = &mut self.follower else {
            self.accept();
            return Received::Nothing;
        };
        let mut buffer = [0; 1024];
        let count = match follower.stream.read(&mut buffer) {
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Received::Nothing,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => return Received::Nothing,
            count => count.unwrap_or(0),
        };
        if follower.is_ready {
            return if count == 0 {
                Received::End
            } else {
                Received::Nothing
            };
        }
        follower.input.push(&buffer[..count]);
        match follower.input.take::<Hello>() {
            Ok(Some(hello)) if hello.id == *id && hello.nonce == self.nonce => {
                follower.is_ready = true;
                self.socket = None;
                Received::Hello
            }
            Ok(None) if count > 0 => Received::Nothing,
            _ => {
                self.follower = None;
                Received::Nothing
            }
        }
    }

    fn accept(&mut self) {
        let Some(socket) = &self.socket else { return };
        let Ok((stream, _)) = socket.listener().accept() else {
            return;
        };
        let is_trusted = verify_peer_uid_std(&stream, current_euid()).is_ok();
        if is_trusted && stream.set_nonblocking(true).is_ok() {
            self.follower = Some(Follower {
                stream,
                is_ready: false,
                input: Decoder::default(),
                output: Vec::new(),
                written: 0,
            });
        }
    }
}

impl Follower {
    /// Writes the current output. Returns false if the socket is full.
    fn write(&mut self) -> io::Result<bool> {
        while self.written < self.output.len() {
            match self.stream.write(&self.output[self.written..]) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(count) => self.written += count,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        self.output.clear();
        self.written = 0;
        Ok(true)
    }
}

#[cfg(test)]
mod tests;
