use std::io::{self, Read};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const PIPE_COLLECT_TIMEOUT: Duration = Duration::from_millis(500);
const MAX_BOUNDED_CMD_BYTES: usize = 256 * 1024;

pub(crate) struct BoundedCmdOutput {
    pub(crate) status_ok: bool,
    pub(crate) code: i32,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
}

fn read_capped_drain(mut reader: impl Read, cap: usize) -> Vec<u8> {
    let mut stored = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let rem = cap.saturating_sub(stored.len());
                if rem > 0 {
                    stored.extend_from_slice(&buf[..n.min(rem)]);
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    stored
}

pub(crate) fn run_command_bounded(
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> Result<BoundedCmdOutput, io::Error> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir("/")
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for key in ["PATH", "HOME", "USER", "TMPDIR", "LANG"] {
        if let Some(val) = std::env::var_os(key) {
            cmd.env(key, val);
        }
    }

    let mut child = cmd.spawn()?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let (out_tx, out_rx) = mpsc::channel();
    thread::spawn(move || {
        let bytes = stdout_pipe
            .map(|r| read_capped_drain(r, MAX_BOUNDED_CMD_BYTES))
            .unwrap_or_default();
        let _ = out_tx.send(bytes);
    });
    let (err_tx, err_rx) = mpsc::channel();
    thread::spawn(move || {
        let bytes = stderr_pipe
            .map(|r| read_capped_drain(r, MAX_BOUNDED_CMD_BYTES))
            .unwrap_or_default();
        let _ = err_tx.send(bytes);
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait()? {
            Some(status) => break status,
            None => {
                let now = Instant::now();
                if now >= deadline {
                    // `sudo` relays SIGTERM to a command it runs as another account; SIGKILL
                    // would leave that command running.
                    let pid = nix::unistd::Pid::from_raw(child.id().cast_signed());
                    let _ = nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM);
                    let grace = Instant::now() + PIPE_COLLECT_TIMEOUT;
                    while child.try_wait()?.is_none() && Instant::now() < grace {
                        thread::sleep(Duration::from_millis(10));
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("{program} timed out after {}ms", timeout.as_millis()),
                    ));
                }
                let rem = deadline.saturating_duration_since(now);
                thread::sleep(rem.min(Duration::from_millis(10)));
            }
        }
    };

    let stdout_bytes = out_rx
        .recv_timeout(PIPE_COLLECT_TIMEOUT)
        .unwrap_or_default();
    let stderr_bytes = err_rx
        .recv_timeout(PIPE_COLLECT_TIMEOUT)
        .unwrap_or_default();
    Ok(BoundedCmdOutput {
        status_ok: status.success(),
        code: status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&stdout_bytes).into_owned(),
        stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
    })
}
