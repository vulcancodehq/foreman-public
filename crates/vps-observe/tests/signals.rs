//! Runs without the test harness, because signals and their mask belong to the whole process.

use std::fs;
use std::io::{Read as _, Write as _, pipe};
use std::os::fd::AsFd as _;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use nix::sys::signal::{Signal, kill, killpg};
use nix::unistd::Pid;
use vps_observe::{ObserveError, RuntimeConfig, Streams, Tools, run, watch_signals};

const TOOL: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/integration/fixtures/tool.sh"
);
const SOURCE: &str = r#"echo $$ > "$dir/pid"
trap 'echo ended >> "$dir/ended"; exit 0' TERM
echo '{"seq":1,"repo":"vulcancodehq/prospector","event":{"type":"paused","repo":"vulcancodehq/prospector"}}'
while :; do sleep 600 >/dev/null 2>&1 & wait; done"#;

/// Observes events in `root`, and reports through the exit status.
fn observe(root: &Path) -> Result<(), ObserveError> {
    let tool = |name: &str| root.join(name);
    let mut config = RuntimeConfig {
        slot_dir: root.join("run/slots"),
        tools: Tools {
            docker: tool("docker"),
            systemctl: tool("systemctl"),
            systemd_run: tool("systemd-run"),
            journalctl: tool("journalctl"),
        },
        ..RuntimeConfig::default()
    };
    config.limits.kill_grace = Duration::from_secs(600);
    config.limits.stream_interval = Duration::ZERO;
    let stop = watch_signals()?;
    let (stdin, stdout) = (std::io::stdin(), std::io::stdout());
    let streams = Streams {
        stdin: stdin.as_fd(),
        stdout: stdout.as_fd(),
        stop: stop.as_fd(),
    };
    run(&config, streams)
}

/// Runs this binary as an observer, and returns it once its source is silent or it refused.
fn start(root: &Path) -> Child {
    let (stdin, mut request) = pipe().unwrap();
    let mut observer = Command::new(std::env::current_exe().unwrap())
        .env("OBSERVE_IN", root)
        .stdin(stdin)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    request.write_all(br#"{"verb":"foreman-events"}"#).unwrap();
    drop(request);
    let _ = observer.stdout.as_mut().unwrap().read(&mut [0; 1]).unwrap();
    observer
}

fn end_with(mut observer: Child, signal: Signal) -> Option<i32> {
    kill(Pid::from_raw(observer.id().cast_signed()), signal).unwrap();
    observer.wait().unwrap().code()
}

fn main() {
    if let Some(root) = std::env::var_os("OBSERVE_IN") {
        let code = match observe(Path::new(&root)) {
            Err(ObserveError::Terminated) => 40,
            Err(ObserveError::Busy) => 41,
            _ => 1,
        };
        std::process::exit(code);
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    for (tool, body) in [("systemd-run", SOURCE), ("systemctl", "")] {
        symlink(TOOL, root.join(tool)).unwrap();
        fs::write(root.join(format!("{tool}.body")), body).unwrap();
    }
    for (count, signal) in [Signal::SIGTERM, Signal::SIGINT, Signal::SIGHUP]
        .into_iter()
        .enumerate()
    {
        assert_eq!(end_with(start(&root), signal), Some(40), "{signal}");
        let ended = fs::read_to_string(root.join("ended")).unwrap();
        assert_eq!(ended.lines().count(), count + 1, "{signal}");
        let calls = fs::read_to_string(root.join("calls")).unwrap();
        let last = calls.lines().last().unwrap();
        assert!(last.starts_with("systemctl -M prospector-foreman stop vps-obs-"));
    }

    let killed = start(&root);
    assert_eq!(start(&root).wait().unwrap().code(), Some(41));
    assert_eq!(end_with(killed, Signal::SIGKILL), None);
    let ended = || {
        fs::read_to_string(root.join("ended"))
            .unwrap()
            .lines()
            .count()
    };
    while cfg!(target_os = "linux") && ended() < 4 {
        std::thread::yield_now();
    }
    let orphan = fs::read_to_string(root.join("pid")).unwrap();
    killpg(
        Pid::from_raw(orphan.trim().parse().unwrap()),
        Signal::SIGKILL,
    )
    .unwrap();
    assert_eq!(end_with(start(&root), Signal::SIGTERM), Some(40));
    println!("signals: ok");
}
