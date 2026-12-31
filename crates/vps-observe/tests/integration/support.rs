use std::fs::{self, File};
use std::io::{PipeReader, PipeWriter, Read as _, Write as _, pipe};
use std::os::fd::AsFd as _;
use std::os::unix::fs::{MetadataExt as _, symlink};
use std::path::{Path, PathBuf};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::Value;
use tempfile::TempDir;
use vps_observe::{ObserveError, RuntimeConfig, Streams, Tools, run};

const TOOL: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/integration/fixtures/tool.sh"
);

/// `CGROUP` stands for the root of the host.
const HOST: &str = r#"{"version":1,"default_target":"prospector","targets":{
    "prospector":{"guest":"prospector-foreman","repo":"vulcancodehq/prospector","guest_cgroup":"CGROUP/cgroup"},
    "second":{"guest":"second-guest","repo":"acme/app","guest_cgroup":"CGROUP/second"}},
    "status_units":["ovh-ci-launcher.service","foreman-tier4-runner.service",
        "foreman-tier4-viewer.service","foreman-artifacts-tunnel.service",
        "systemd-nspawn@prospector-foreman.service","prospector-foreman-watchdog.timer"],
    "log_units":["foreman-tier4-viewer.service","foreman-artifacts-tunnel.service"],
    "docker":{"ci_prefix":"ovh-vps4-","compose_prefix":"prospector-monitoring-","containers":[
        {"name":"prospector-alert-bridge","aliases":["alert-bridge"]},{"name":"vmalert"},{"name":"caddy"}]}}"#;
pub const FULL_POLICY: &str = r#"{"version":1,"docker_logs":["vmalert"],
    "unit_logs":["foreman-tier4-viewer.service"],"foreman_log_lane":true,
    "foreman_log_review":true,"foreman_log_qa":true}"#;
pub const ATTEMPT: &str = "3f2504e0-4f89-41d3-9a0c-0305e82c3301";
pub const UNIT_LOGS: &str = r#"{"verb":"unit-logs","unit":"foreman-tier4-viewer.service"}"#;

/// Longer than any test runs, for limits that a test must not reach.
const NEVER: Duration = Duration::from_secs(600);
const GRACE: Duration = Duration::from_secs(15);

/// Prints a line, then stays silent until `SIGTERM`, which it records in `ended`.
pub fn silent_source(line: &str) -> String {
    format!(
        "exec /usr/bin/perl '{}/tests/integration/fixtures/silent.pl' \"$dir\" '{line}'",
        env!("CARGO_MANIFEST_DIR")
    )
}

pub fn lane_logs() -> String {
    format!(r#"{{"verb":"foreman-log-lane","attempt_id":"{ATTEMPT}"}}"#)
}

pub fn review_log() -> String {
    format!(r#"{{"verb":"foreman-log-review","job_id":"{ATTEMPT}"}}"#)
}

pub fn qa_log() -> String {
    format!(r#"{{"verb":"foreman-log-qa","assessment_id":"{ATTEMPT}"}}"#)
}

pub fn second(request: &str) -> String {
    request.replacen('}', r#","target":"second"}"#, 1)
}

/// A host whose programs are shell snippets in a private directory.
pub struct Host {
    pub config: RuntimeConfig,
    pub root: PathBuf,
    _dir: TempDir,
}

impl Host {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for tool in ["docker", "systemctl", "systemd-run", "journalctl"] {
            symlink(TOOL, root.join(tool)).unwrap();
            fs::write(root.join(format!("{tool}.body")), "").unwrap();
        }
        fs::write(root.join("calls"), "").unwrap();
        fs::create_dir(root.join("etc")).unwrap();
        let inventory = HOST.replace("CGROUP", root.to_str().unwrap());
        fs::write(root.join("etc/host.json"), inventory).unwrap();
        let mut config = RuntimeConfig {
            host_path: root.join("etc/host.json"),
            policy_path: root.join("etc/policy.json"),
            policy_uid: fs::metadata(&root).unwrap().uid(),
            slot_dir: root.join("run/slots"),
            tools: Tools {
                docker: root.join("docker"),
                systemctl: root.join("systemctl"),
                systemd_run: root.join("systemd-run"),
                journalctl: root.join("journalctl"),
            },
            proc_root: root.join("proc"),
            disk_root: root.clone(),
            ..RuntimeConfig::default()
        };
        let limits = &mut config.limits;
        limits.request_deadline = NEVER;
        limits.summary_deadline = NEVER;
        limits.write_stall = NEVER;
        limits.stop_deadline = NEVER;
        limits.kill_grace = GRACE;
        limits.policy_interval = Duration::from_millis(5);
        limits.admission_interval = Duration::ZERO;
        limits.stream_interval = Duration::ZERO;
        Self {
            config,
            root,
            _dir: dir,
        }
    }

    pub fn tool(&self, name: &str, body: &str) {
        fs::write(self.root.join(format!("{name}.body")), body).unwrap();
    }

    pub fn policy(&self, text: &str) {
        let next = self.root.join("etc/next.json");
        fs::write(&next, text).unwrap();
        fs::rename(next, &self.config.policy_path).unwrap();
    }

    pub fn read(&self, name: &str) -> String {
        fs::read_to_string(self.root.join(name)).unwrap_or_default()
    }

    /// Command lines of the started programs, in order.
    pub fn calls(&self) -> Vec<String> {
        self.read("calls").lines().map(str::to_owned).collect()
    }

    pub fn hold(&self, slot: &str) -> Held {
        fs::create_dir_all(&self.config.slot_dir).unwrap();
        let file = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.config.slot_dir.join(slot))
            .unwrap();
        file.try_lock().unwrap();
        Held(file)
    }

    pub fn start(&self, request: &[u8]) -> Observer {
        let mut observer = self.connect();
        let mut stdin = observer.stdin.take().unwrap();
        // The observer can refuse the request before it reads all of it.
        let _ = stdin.write_all(request);
        observer
    }

    /// Starts an observer whose stdin stays open.
    pub fn connect(&self) -> Observer {
        let (stdin, stdin_writer) = pipe().unwrap();
        let (stdout_reader, stdout) = pipe().unwrap();
        let (stop, stop_writer) = pipe().unwrap();
        let config = self.config.clone();
        let thread = thread::spawn(move || {
            let streams = Streams {
                stdin: stdin.as_fd(),
                stdout: stdout.as_fd(),
                stop: stop.as_fd(),
            };
            run(&config, streams)
        });
        Observer {
            stdin: Some(stdin_writer),
            stdout: Some(stdout_reader),
            stop: Some(stop_writer),
            thread,
        }
    }

    pub fn ask(&self, request: &str) -> (Result<(), ObserveError>, String) {
        self.start(request.as_bytes()).finish()
    }

    pub fn answer(&self, request: &str) -> Value {
        let (result, output) = self.ask(request);
        assert_eq!(result, Ok(()), "{request}");
        assert_eq!(output.matches('\n').count(), 1, "{output}");
        serde_json::from_str(&output).unwrap()
    }

    /// The guest unit that the last `systemd-run` named, if `systemctl` stopped exactly it.
    pub fn stopped_unit(&self) -> Option<String> {
        let calls = self.calls();
        let started = calls.iter().rfind(|call| call.starts_with("systemd-run"))?;
        let unit = started.split("--unit=").nth(1)?.split(' ').next()?;
        let stop = format!("systemctl -M prospector-foreman stop {unit}");
        (calls.last() == Some(&stop)).then(|| unit.to_owned())
    }
}

/// A slot that another process seems to use.
pub struct Held(File);

impl Drop for Held {
    fn drop(&mut self) {
        self.0.unlock().unwrap();
    }
}

pub struct Observer {
    pub stdin: Option<PipeWriter>,
    pub stdout: Option<PipeReader>,
    pub stop: Option<PipeWriter>,
    pub thread: JoinHandle<Result<(), ObserveError>>,
}

impl Observer {
    pub fn finish(mut self) -> (Result<(), ObserveError>, String) {
        let mut output = String::new();
        let mut stdout = self.stdout.take().unwrap();
        stdout.read_to_string(&mut output).unwrap();
        (self.thread.join().unwrap(), output)
    }

    pub fn read_line(&mut self) -> String {
        let stdout = self.stdout.as_mut().unwrap();
        let mut line = Vec::new();
        let mut byte = [0];
        while !line.ends_with(b"\n") {
            stdout.read_exact(&mut byte).unwrap();
            line.push(byte[0]);
        }
        String::from_utf8(line).unwrap()
    }
}

pub fn write_all(root: &Path, files: &[(&str, &str)]) {
    for (path, text) in files {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
}

pub fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}
