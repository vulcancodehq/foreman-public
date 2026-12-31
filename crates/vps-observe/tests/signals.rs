//! Runs without the test harness, because signals and their mask belong to the whole process.

use std::fs;
use std::io::{Read as _, Write as _, pipe};
use std::os::fd::AsFd as _;
use std::os::unix::fs::{MetadataExt as _, symlink};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use nix::errno::Errno;
use nix::sys::signal::{Signal, kill, killpg};
use nix::unistd::Pid;
use vps_observe::{ObserveError, RuntimeConfig, Streams, Tools, run, watch_signals};

const TOOL: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/integration/fixtures/tool.sh"
);
const SOURCE: &str = concat!(
    "exec /usr/bin/perl '",
    env!("CARGO_MANIFEST_DIR"),
    "/tests/integration/fixtures/silent.pl' \"$dir\" ",
    r#"'{"seq":1,"repo":"vulcancodehq/prospector","event":{"type":"paused","repo":"vulcancodehq/prospector"}}'"#
);
const HOST: &str = r#"{"version":1,"default_target":"prospector","status_units":[],"log_units":[],
    "targets":{"prospector":{"guest":"prospector-foreman","repo":"vulcancodehq/prospector"}}}"#;
const GRACE: Duration = Duration::from_secs(15);

/// Observes events in `root`, and reports through the exit status.
fn observe(root: &Path) -> Result<(), ObserveError> {
    let tool = |name: &str| root.join(name);
    let mut config = RuntimeConfig {
        host_path: root.join("host.json"),
        policy_uid: fs::metadata(root).map_err(|_| ObserveError::Io)?.uid(),
        slot_dir: root.join("run/slots"),
        tools: Tools {
            docker: tool("docker"),
            systemctl: tool("systemctl"),
            systemd_run: tool("systemd-run"),
            journalctl: tool("journalctl"),
        },
        ..RuntimeConfig::default()
    };
    config.limits.kill_grace = GRACE;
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

/// Kills the group of a source that lost its observer. The group can already be gone.
fn kill_orphan(group: Pid) {
    match killpg(group, Signal::SIGKILL) {
        Ok(()) | Err(Errno::ESRCH) => {}
        Err(error) => panic!("kill the orphaned source {group}: {error}"),
    }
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
    fs::write(root.join("host.json"), HOST).unwrap();
    let ended = || {
        fs::read_to_string(root.join("ended"))
            .unwrap()
            .lines()
            .count()
    };
    for (count, signal) in [Signal::SIGTERM, Signal::SIGINT, Signal::SIGHUP]
        .into_iter()
        .enumerate()
    {
        assert_eq!(end_with(start(&root), signal), Some(40), "{signal}");
        assert_eq!(ended(), count + 1, "{signal}");
        let calls = fs::read_to_string(root.join("calls")).unwrap();
        let last = calls.lines().last().unwrap();
        assert!(last.starts_with("systemctl -M prospector-foreman stop vps-obs-"));
    }

    let killed = start(&root);
    let orphan = fs::read_to_string(root.join("pid")).unwrap();
    let orphan = Pid::from_raw(orphan.trim().parse().unwrap());
    assert_eq!(start(&root).wait().unwrap().code(), Some(41));
    assert_eq!(end_with(killed, Signal::SIGKILL), None);
    if cfg!(target_os = "linux") {
        let deadline = Instant::now() + GRACE;
        while ended() < 4 {
            if Instant::now() >= deadline {
                kill_orphan(orphan);
                panic!("the source outlived its observer");
            }
            std::thread::yield_now();
        }
    } else {
        kill_orphan(orphan);
    }
    let before = ended();
    assert_eq!(end_with(start(&root), Signal::SIGTERM), Some(40));
    assert_eq!(ended(), before + 1);
    println!("signals: ok");
}
