use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use foreman_runtime::{
    SUDO_BIN_PATH, SignalTarget, SudoSignalAuthority, build_sudo_signal_argv,
    list_live_pgid_members,
};
use nix::errno::Errno;
use nix::sys::signal::{Signal, kill, killpg};
use nix::unistd::Pid;

use crate::error::{ForemandError, ForemandResult};

use super::paths::{clean_abs_utf8, ws_err};

const ENV_BIN_PATH: &str = "/usr/bin/env";
const DEFAULT_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
const SIGNAL_TIMEOUT: Duration = Duration::from_secs(5);
const GROUP_EXIT_TIMEOUT: Duration = Duration::from_secs(5);
pub(super) const PROVISION_STEP_PREFIX: &str = "foreman checkout step ";
pub(super) const MAX_COMMAND_STDERR_BYTES: usize = 64 * 1024;
pub(super) const MAX_COMMAND_STDOUT_BYTES: usize = 1024 * 1024;
/// `sudo -n -u <user> -- /usr/bin/env <tail...>`: the documented sudoers rule permits only
/// `/usr/bin/env` as the lane user, so every restricted command runs through it.
fn sudo_argv(user: &str, tail: &[&str]) -> Vec<String> {
    ["-n", "-u", user, "--", ENV_BIN_PATH]
        .iter()
        .chain(tail)
        .map(|s| (*s).to_owned())
        .collect()
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    pub success: bool,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl CommandOutput {
    pub(super) fn last_stdout_line(&self) -> Option<&str> {
        self.stdout
            .lines()
            .map(str::trim)
            .rfind(|line| !line.is_empty())
    }
}

/// Injectable command runner seam for deterministic tests of `sudo -n -u` operations.
pub trait CommandRunner: Send + Sync {
    fn run(&self, program: &str, args: &[String]) -> ForemandResult<CommandOutput>;
    fn run_with_stdin(
        &self,
        _program: &str,
        _args: &[String],
        _stdin: &[u8],
    ) -> ForemandResult<CommandOutput> {
        Err(ws_err(
            "run_with_stdin is not supported by this command runner",
        ))
    }

    /// Runs an operation that needs a different deadline from the runner's default.
    fn run_with_stdin_timeout(
        &self,
        program: &str,
        args: &[String],
        stdin: &[u8],
        _timeout: Duration,
    ) -> ForemandResult<CommandOutput> {
        self.run_with_stdin(program, args, stdin)
    }
}

/// Production command runner with sanitized environment, bounded stderr capture, and timeout.
#[derive(Debug, Clone)]
pub struct OsCommandRunner {
    timeout: Duration,
    signal_authority: SudoSignalAuthority,
}
impl Default for OsCommandRunner {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_COMMAND_TIMEOUT,
            signal_authority: SudoSignalAuthority::default(),
        }
    }
}
impl OsCommandRunner {
    pub(super) const PROVISION_TIMEOUT: Duration = Duration::from_secs(450);

    pub fn with_timeout(timeout: Duration) -> Self {
        Self {
            timeout,
            ..Self::default()
        }
    }

    pub fn with_signal_authority(mut self, authority: SudoSignalAuthority) -> Self {
        self.signal_authority = authority;
        self
    }
}

pub(super) fn read_bounded(pipe: impl Read, limit: usize) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    pipe.take((limit as u64).saturating_add(1))
        .read_to_end(&mut out)?;
    if out.len() > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("command output exceeds {limit} bytes"),
        ));
    }
    Ok(out)
}

pub(super) fn read_child_pipe(pipe: Option<impl Read>, limit: usize) -> io::Result<Vec<u8>> {
    let pipe = pipe.ok_or_else(|| io::Error::other("missing child pipe"))?;
    read_bounded(pipe, limit)
}

fn wait_unreaped(pid: Pid) {
    let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::uninit();
    loop {
        // SAFETY: waitid writes to a valid siginfo_t output buffer, which is never read here.
        let rc = unsafe {
            libc::waitid(
                libc::P_PID,
                pid.as_raw() as libc::id_t,
                info.as_mut_ptr(),
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        if rc == 0 || Errno::last() != Errno::EINTR {
            break;
        }
    }
}

fn notify_on_completion<T: Send + 'static>(
    done: Sender<()>,
    work: impl FnOnce() -> T + Send + 'static,
) -> JoinHandle<T> {
    thread::spawn(move || {
        let result = work();
        let _ = done.send(());
        result
    })
}

struct RunningCommand {
    child: Child,
    waiter: JoinHandle<()>,
    stdout: JoinHandle<io::Result<Vec<u8>>>,
    stderr: JoinHandle<io::Result<Vec<u8>>>,
    done: Receiver<()>,
    tasks: usize,
}

impl RunningCommand {
    fn start(mut child: Child, input: Option<&[u8]>) -> Self {
        let (notify, done) = mpsc::channel();
        let mut tasks = 3;
        if let (Some(bytes), Some(mut stdin)) = (input, child.stdin.take()) {
            let bytes = bytes.to_vec();
            notify_on_completion(notify.clone(), move || {
                let _ = stdin.write_all(&bytes);
            });
            tasks += 1;
        }
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let stdout = notify_on_completion(notify.clone(), move || {
            read_child_pipe(stdout, MAX_COMMAND_STDOUT_BYTES)
        });
        let stderr = notify_on_completion(notify.clone(), move || {
            read_child_pipe(stderr, MAX_COMMAND_STDERR_BYTES)
        });
        let pid = Pid::from_raw(child.id() as i32);
        let waiter = notify_on_completion(notify, move || wait_unreaped(pid));
        Self {
            child,
            waiter,
            stdout,
            stderr,
            done,
            tasks,
        }
    }

    fn wait_for_tasks(&mut self, timeout: Duration) -> bool {
        let started = Instant::now();
        while self.tasks > 0 {
            if self
                .done
                .recv_timeout(timeout.saturating_sub(started.elapsed()))
                .is_err()
            {
                return false;
            }
            self.tasks -= 1;
        }
        true
    }

    fn finish(
        mut self,
        summary: &str,
        runner: &OsCommandRunner,
        lane_user: Option<&str>,
    ) -> ForemandResult<CommandOutput> {
        if !self.wait_for_tasks(runner.timeout) {
            let (stderr, signal_error) = self.terminate(runner, lane_user);
            return Err(command_timeout(
                summary,
                runner.timeout,
                stderr.as_deref(),
                signal_error.as_ref(),
            )
            .into());
        }
        let _ = self.waiter.join();
        let status = self
            .child
            .wait()
            .map_err(|e| ws_err(format!("wait {summary}: {e}")))?;
        let stdout = self
            .stdout
            .join()
            .map_err(|_| ws_err(format!("{summary}: stdout reader panicked")))?
            .map_err(|e| ws_err(format!("{summary}: stdout: {e}")))?;
        let stderr = self
            .stderr
            .join()
            .map_err(|_| ws_err(format!("{summary}: stderr reader panicked")))?
            .map_err(|e| io::Error::new(e.kind(), format!("{summary}: stderr: {e}")))?;
        Ok(CommandOutput {
            success: status.success(),
            exit_code: status.code(),
            stdout: String::from_utf8_lossy(&stdout).into_owned(),
            stderr: String::from_utf8_lossy(&stderr).trim().to_owned(),
        })
    }

    fn terminate(
        mut self,
        runner: &OsCommandRunner,
        lane_user: Option<&str>,
    ) -> (Option<Vec<u8>>, Option<ForemandError>) {
        let pgid = self.child.id();
        let signal_error = if let Some(user) = lane_user {
            runner.signal_lane_group(user, pgid).err()
        } else {
            let pid = Pid::from_raw(pgid as i32);
            let _ = killpg(pid, Signal::SIGKILL);
            let _ = kill(pid, Signal::SIGKILL);
            None
        };
        let deadline = Instant::now() + GROUP_EXIT_TIMEOUT;
        if self.wait_for_tasks(GROUP_EXIT_TIMEOUT) && wait_group_exit(pgid, deadline) {
            let _ = self.waiter.join();
            let _ = self.child.wait();
            let stderr = Some(
                self.stderr
                    .join()
                    .ok()
                    .and_then(Result::ok)
                    .unwrap_or_default(),
            );
            return (stderr, signal_error);
        }
        let _ = thread::Builder::new()
            .name("foreman-command-reaper".to_owned())
            .spawn(move || {
                let _ = self.waiter.join();
                let _ = self.child.wait();
            });
        (None, signal_error)
    }
}

fn wait_group_exit(pgid: u32, deadline: Instant) -> bool {
    loop {
        match list_live_pgid_members(pgid, 0) {
            Ok(members) if members.is_empty() => return true,
            Ok(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            _ => return false,
        }
    }
}

fn command_timeout(
    summary: &str,
    timeout: Duration,
    stderr: Option<&[u8]>,
    signal_error: Option<&ForemandError>,
) -> io::Error {
    let mut detail = match stderr {
        None => " (process group exit could not be confirmed)".to_owned(),
        Some(stderr) => String::from_utf8_lossy(stderr)
            .lines()
            .rev()
            .filter_map(|line| line.strip_prefix(PROVISION_STEP_PREFIX))
            .find(|step| {
                matches!(
                    *step,
                    "clone/writable"
                        | "git init"
                        | "git fetch"
                        | "git cat-file"
                        | "git update-ref"
                        | "git read-tree"
                )
            })
            .map_or_else(String::new, |step| format!(" during {step}")),
    };
    if let Some(err) = signal_error {
        detail.push_str(&format!(". Process group signal failed ({err})"));
    }
    io::Error::new(
        io::ErrorKind::TimedOut,
        format!("{summary} timed out after {timeout:?}{detail}"),
    )
}

pub(super) fn lane_command(program: impl AsRef<OsStr>) -> Command {
    let mut cmd = Command::new(program);
    cmd.env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("LC_ALL", "C")
        .stdin(Stdio::null());
    cmd
}

impl OsCommandRunner {
    fn run_internal(
        &self,
        program: &str,
        args: &[String],
        stdin_bytes: Option<&[u8]>,
    ) -> ForemandResult<CommandOutput> {
        let mut command = lane_command(program);
        command.args(args);
        let lane_user = match (program, args) {
            (SUDO_BIN_PATH, [noninteractive, flag, user, separator, env, ..])
                if noninteractive == "-n"
                    && flag == "-u"
                    && separator == "--"
                    && env == ENV_BIN_PATH =>
            {
                Some(user.as_str())
            }
            _ => None,
        };
        match self.run_command(
            command,
            &format!("{program} [arguments redacted]"),
            lane_user,
            stdin_bytes,
        ) {
            Err(ForemandError::Io(err))
                if program != SUDO_BIN_PATH && err.kind() == io::ErrorKind::TimedOut =>
            {
                Err(ws_err(err.to_string()))
            }
            result => result,
        }
    }

    fn run_command(
        &self,
        mut command: Command,
        summary: &str,
        lane_user: Option<&str>,
        stdin_bytes: Option<&[u8]>,
    ) -> ForemandResult<CommandOutput> {
        // SAFETY: setsid only invokes a POSIX system call before exec. A new session prevents sudo from reusing a controlling terminal.
        unsafe { command.pre_exec(|| nix::unistd::setsid().map(drop).map_err(io::Error::from)) };
        let child = command
            .stdin(if stdin_bytes.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| ws_err(format!("spawn {summary}: {e}")))?;
        RunningCommand::start(child, stdin_bytes).finish(summary, self, lane_user)
    }

    fn lane_group_signal_command(&self, user: &str, pgid: u32) -> ForemandResult<Command> {
        let (bin, args) = build_sudo_signal_argv(
            user,
            &self.signal_authority,
            libc::SIGKILL,
            SignalTarget::ProcessGroup(pgid),
        )?;
        let mut command = lane_command(bin.as_os_str());
        command.args(args);
        Ok(command)
    }

    fn signal_lane_group(&self, user: &str, pgid: u32) -> ForemandResult<()> {
        let command = self.lane_group_signal_command(user, pgid)?;
        let helper = self.signal_authority.binary_path().display();
        let summary = format!("sudo -- /usr/bin/env -- {helper} -KILL [process group]");
        let output =
            Self::with_timeout(SIGNAL_TIMEOUT).run_command(command, &summary, None, None)?;
        if !output.success {
            return Err(ws_err(format!("{summary}: command exited unsuccessfully")));
        }
        Ok(())
    }
}

impl CommandRunner for OsCommandRunner {
    fn run(&self, program: &str, args: &[String]) -> ForemandResult<CommandOutput> {
        self.run_internal(program, args, None)
    }

    fn run_with_stdin(
        &self,
        program: &str,
        args: &[String],
        stdin: &[u8],
    ) -> ForemandResult<CommandOutput> {
        self.run_internal(program, args, Some(stdin))
    }

    fn run_with_stdin_timeout(
        &self,
        program: &str,
        args: &[String],
        stdin: &[u8],
        timeout: Duration,
    ) -> ForemandResult<CommandOutput> {
        Self {
            timeout,
            ..self.clone()
        }
        .run_internal(program, args, Some(stdin))
    }
}

/// The installed `foremand` binary, which the lane runs for its own side of an operation.
pub(super) fn foremand_exe() -> ForemandResult<PathBuf> {
    let exe = std::env::current_exe()?;
    #[cfg(feature = "test-support")]
    let exe = exe
        .ancestors()
        .find(|p| p.ends_with("deps") || p.ends_with("build"))
        .and_then(|path| path.parent())
        .map(|p| p.join("foremand"))
        .unwrap_or(exe);
    Ok(exe)
}

pub(super) fn workspace_argv(user: &str, args: &[&str]) -> ForemandResult<Vec<String>> {
    let exe = foremand_exe()?;
    let mut argv = sudo_argv(user, &[clean_abs_utf8(&exe)?, "workspace-op"]);
    argv.extend(args.iter().map(|s| s.to_string()));
    Ok(argv)
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader};

    use super::*;

    #[test]
    fn provisioning_signals_use_the_configured_sudo_helper() -> ForemandResult<()> {
        let helper = "/usr/local/libexec/foreman-custom-kill";
        let runner =
            OsCommandRunner::default().with_signal_authority(SudoSignalAuthority::SignalHelper {
                helper_path: helper.into(),
            });
        let signal = runner.lane_group_signal_command("foreman-lane", 42)?;
        assert_eq!(signal.get_program(), OsStr::new(SUDO_BIN_PATH));
        assert!(
            signal.get_args().eq([
                "-n",
                "-u",
                "foreman-lane",
                "--",
                "/usr/bin/env",
                "--",
                helper,
                "-KILL",
                "--",
                "-42",
            ]
            .map(OsStr::new))
        );
        Ok(())
    }

    #[test]
    fn provisioning_timeout_names_the_step_and_waits_for_the_entire_group() -> ForemandResult<()> {
        let mut child = lane_command("/bin/sh")
            .args(["-c", "printf 'foreman checkout step git fetch\\n' >&2\n/bin/sh -c 'kill -STOP \"$$\"' &\nprintf 'ready\\n'\nwait"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("missing readiness pipe"))?;
        let mut ready = String::new();
        BufReader::new(stdout).read_line(&mut ready)?;
        let pgid = child.id();
        let members = list_live_pgid_members(pgid, 0)?;
        let result = RunningCommand::start(child, None).finish(
            "workspace-op provision [arguments redacted]",
            &OsCommandRunner::with_timeout(Duration::ZERO),
            None,
        );
        assert_eq!(ready.trim_end(), "ready");
        assert!(members.len() >= 2);
        assert!(
            matches!(result, Err(ForemandError::Io(err)) if err.kind() == io::ErrorKind::TimedOut
            && err.to_string().contains("workspace-op provision") && err.to_string().contains("during git fetch"))
        );
        assert!(list_live_pgid_members(pgid, 0)?.is_empty());
        Ok(())
    }
}
