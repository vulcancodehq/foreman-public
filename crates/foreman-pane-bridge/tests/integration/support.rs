use std::fs::{self, File, OpenOptions};
use std::io::{Read as _, Write as _};
use std::os::fd::AsFd as _;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::signal::{Signal, kill};
use nix::sys::stat::Mode;
use nix::unistd::{Pid, mkfifo};
use serde_json::{Value, json};
use tempfile::TempDir;

const TOOL: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/integration/fixtures/tool.sh"
);
pub const BRIDGE: &str = env!("CARGO_BIN_EXE_foreman-pane-bridge");
pub const REPO: &str = "vulcancodehq/prospector";
pub const ATTEMPT: &str = "a1b2c3d4-4f89-41d3-9a0c-0305e82c3301";

/// A named pipe. Reading blocks until its text arrives, so no test needs a pause.
pub struct Pipe {
    file: File,
    text: String,
}

impl Pipe {
    fn new(path: &Path) -> Self {
        mkfifo(path, Mode::S_IRUSR | Mode::S_IWUSR).unwrap();
        // Holding both ends keeps the pipe open between its writers.
        let file = OpenOptions::new().read(true).write(true).open(path);
        Self {
            file: file.unwrap(),
            text: String::new(),
        }
    }

    /// Returns the text up to and with the next `end`. Fails if the program is stuck.
    pub fn until(&mut self, end: &str) -> String {
        loop {
            if let Some(at) = self.text.find(end) {
                let rest = self.text.split_off(at + end.len());
                return std::mem::replace(&mut self.text, rest);
            }
            let mut fds = [PollFd::new(self.file.as_fd(), PollFlags::POLLIN)];
            let ready = poll(&mut fds, PollTimeout::from(30_000_u16)).unwrap();
            assert_ne!(ready, 0, "{end:?} never came after {:?}", self.text);
            let mut buffer = [0; 65_536];
            let count = self.file.read(&mut buffer).unwrap();
            self.text
                .push_str(&String::from_utf8_lossy(&buffer[..count]));
        }
    }

    /// Reads calls until each of `starts` has begun one, in any order.
    pub fn all_calls(&mut self, starts: &[&str]) {
        let mut missing = starts.to_vec();
        while !missing.is_empty() {
            let call = self.until("\n");
            missing.retain(|start| !call.starts_with(start));
        }
    }

    /// Returns the calls up to the first that starts with `start`.
    pub fn call(&mut self, start: &str) -> Vec<String> {
        let mut calls = Vec::new();
        loop {
            let call = self.until("\n").trim_end().to_owned();
            let is_last = call.starts_with(start);
            calls.push(call);
            if is_last {
                return calls;
            }
        }
    }
}

/// A machine whose programs are fakes in a private directory.
pub struct Host {
    pub root: PathBuf,
    pub calls: Pipe,
    pub hc: Pipe,
    pub herdr: Pipe,
    _dir: TempDir,
}

impl Host {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for tool in ["foreman", "sudo", "hc", "herdr"] {
            symlink(TOOL, root.join(tool)).unwrap();
        }
        fs::create_dir(root.join("terminals")).unwrap();
        fs::create_dir(root.join("panes")).unwrap();
        mkfifo(&root.join("feed"), Mode::S_IRUSR | Mode::S_IWUSR).unwrap();
        let host = Self {
            calls: Pipe::new(&root.join("calls")),
            hc: Pipe::new(&root.join("hc.screen")),
            herdr: Pipe::new(&root.join("herdr.screen")),
            root,
            _dir: dir,
        };
        host.write("herdr_terminal", "term_1");
        host.write("last_terminal", "100");
        host.write("last_pane", "1");
        host.write("log.jsonl", "");
        host.snapshot(10, &json!([lane()]));
        host
    }

    pub fn write(&self, name: &str, text: &str) {
        fs::write(self.root.join(name), text).unwrap();
    }

    /// Sets what `foreman status` and `foreman lanes` answer.
    pub fn snapshot(&self, cursor: i64, lanes: &Value) {
        let status = json!({"event_cursor": cursor, "repos": [{"repo": REPO}], "lanes": lanes,
            "open_notices": []});
        self.write("status.json", &status.to_string());
        let lanes = json!({"repo": REPO, "all": false, "lanes": lanes});
        self.write("lanes.json", &lanes.to_string());
    }

    /// Returns the calls so far. No program may still be running.
    pub fn rest_of_calls(&mut self) -> Vec<String> {
        self.calls.file.write_all(b"end\n").unwrap();
        self.calls.call("end")
    }

    /// The process of the follower in the last `herdr` pane.
    pub fn herdr_follower(&self) -> Pid {
        let pid = fs::read_to_string(self.root.join("herdr.state.pid")).unwrap();
        Pid::from_raw(pid.trim().parse().unwrap())
    }

    pub fn state_dir(&self) -> PathBuf {
        self.root.join("state")
    }

    pub fn start(&self, args: &[&str]) -> Bridge {
        let mut command = Command::new(BRIDGE);
        command.arg("run").arg("--state-dir").arg(self.state_dir());
        for tool in ["foreman", "sudo", "hc", "herdr"] {
            command.arg(format!("--{tool}-bin"));
            command.arg(self.root.join(tool));
        }
        for sidecar in ["PAIR_REVIEWER", "PAIR_QA"] {
            command.env_remove(format!("{sidecar}_UID"));
        }
        command.env("PAIR_REVIEWER_SOCKET", self.root.join("reviewer.sock"));
        command.env("PAIR_QA_FOUNDER_SOCKET", self.root.join("qa.sock"));
        let child = command.args(args).stdin(Stdio::null()).spawn().unwrap();
        Bridge(child)
    }

    /// Waits until the bridge reads events, and returns the writer of its stream.
    pub fn feed(&self) -> File {
        let feed = OpenOptions::new().write(true).open(self.root.join("feed"));
        feed.unwrap()
    }

    /// Adds a terminal that `hc` lists as ended.
    pub fn terminal(&self, address: &str, labels: &str) {
        self.write(&format!("terminals/{address}.labels"), labels);
        self.write(&format!("terminals/{address}.state"), "finished");
    }

    /// Adds a running terminal of a human. `facts` extends its JSON description.
    pub fn live_terminal(&self, address: &str, labels: &str, facts: &str) {
        self.write(&format!("terminals/{address}.labels"), labels);
        self.write(&format!("terminals/{address}.state"), "live");
        self.write(&format!("terminals/{address}.facts"), facts);
    }

    /// The address of the terminal that the bridge created.
    pub fn owned_terminal(&self) -> String {
        self.owned_terminal_of("")
    }

    /// The address of the terminal that the bridge created for an agent whose identifier starts
    /// with `id`.
    pub fn owned_terminal_of(&self, id: &str) -> String {
        let files = fs::read_dir(self.root.join("terminals")).unwrap();
        let names = files.map(|file| file.unwrap().file_name().into_string().unwrap());
        let mut owned = names.filter_map(|name| {
            let address = name.strip_suffix(".labels")?;
            let labels = fs::read_to_string(self.root.join("terminals").join(&name)).unwrap();
            let is_owned = address.starts_with("t1") && address.len() > 2;
            (is_owned && labels.contains(&format!("foreman_id={id}"))).then(|| address.to_owned())
        });
        owned.next().unwrap()
    }

    pub fn has_pane(&self, pane: &str) -> bool {
        self.root.join("panes").join(pane).exists()
    }

    pub fn has_terminal(&self, address: &str) -> bool {
        self.root
            .join(format!("terminals/{address}.labels"))
            .exists()
    }
}

impl Drop for Host {
    /// No test may close a `herdr` pane, because a human could be using it.
    fn drop(&mut self) {
        let is_closed = self.root.join("pane_closed").exists();
        assert!(!is_closed || std::thread::panicking(), "a pane was closed");
    }
}

pub fn lane() -> Value {
    json!({"attempt_id": ATTEMPT, "repo": REPO, "issue": 3576, "attempt_num": 1,
        "state": "running", "route": "default", "account": "primary", "started_at": 1})
}

pub fn send(feed: &mut File, event: &Value) {
    feed.write_all(format!("{event}\n").as_bytes()).unwrap();
}

/// A running bridge, which never outlives its test.
pub struct Bridge(Child);

impl Bridge {
    pub fn stop(mut self) {
        let pid = Pid::from_raw(self.0.id().cast_signed());
        kill(pid, Signal::SIGTERM).unwrap();
        assert_eq!(self.0.wait().unwrap().code(), Some(0));
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
