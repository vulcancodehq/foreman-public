use std::io;
use std::process::Command;
use std::time::Duration;

const MAX_BOUNDED_CMD_BYTES: usize = 256 * 1024;

pub(crate) struct BoundedCmdOutput {
    pub(crate) status_ok: bool,
    pub(crate) code: i32,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
}

pub(crate) fn run_command_bounded(
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> Result<BoundedCmdOutput, io::Error> {
    let mut cmd = Command::new(program);
    cmd.args(args).current_dir("/").env_clear();
    for key in ["PATH", "HOME", "USER", "TMPDIR", "LANG"] {
        if let Some(val) = std::env::var_os(key) {
            cmd.env(key, val);
        }
    }

    let output = foreman_ipc::cmd::run_command_bounded(&mut cmd, timeout, MAX_BOUNDED_CMD_BYTES)
        .map_err(|err| match err.kind() {
            io::ErrorKind::TimedOut => io::Error::new(
                io::ErrorKind::TimedOut,
                format!("{program} timed out after {}ms", timeout.as_millis()),
            ),
            _ => err,
        })?;
    Ok(BoundedCmdOutput {
        status_ok: output.status.success(),
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}
