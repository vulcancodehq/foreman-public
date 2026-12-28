//! Runs a judge through `sudo` as its own account.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::Permissions;
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use foreman_harness::{CapturedOutput, ReadonlyRequest, ReadonlyTools, driver_for};
use foreman_runtime::subprocess::{
    IsolatedSubprocessOptions, OutputDrainPolicy, SubprocessOutcome,
    run_isolated_subprocess_with_spawn,
};
use foreman_runtime::{
    ProcessIdentity, SUDO_BIN_PATH, SignalTarget, SudoSignalAuthority, build_sudo_signal_argv,
    list_live_pgid_members, process_start_time_ns,
};
use secrecy::ExposeSecret;
use serde_json::Value;
use tokio::process::Command;
use tokio::sync::{mpsc, watch};

use super::{BoxFuture, JudgeError, JudgeProfile, JudgeRequest, JudgeRunner, OnSpawn};
use crate::config::{JudgeConfig, JudgeOverride};

const ENV_BIN: &str = "/usr/bin/env";
const JUDGE_PATH: &str = "/usr/local/bin:/opt/homebrew/bin:/usr/bin:/bin";
const GIT_TIMEOUT: Duration = Duration::from_secs(120);
const SIGNAL_TIMEOUT: Duration = Duration::from_secs(5);
const KILL_TIMEOUT: Duration = Duration::from_secs(15);
const KILL_INTERVAL: Duration = Duration::from_millis(100);
const NICE_BIN: &str = "/usr/bin/nice";
const MAX_STDOUT_BYTES: usize = 32 * 1024 * 1024;
const MAX_STDERR_BYTES: usize = 64 * 1024;
const JUDGE_GIT_COMMANDS: &[&str] = &[
    "grep",
    "show",
    "log",
    "diff",
    "blame",
    "ls-files",
    "cat-file",
    "rev-parse",
];

/// Starts the time limit of one job and ends when the job is overdue.
pub type Expiry = Arc<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>;

pub struct SudoJudge {
    sudo: PathBuf,
    config: JudgeConfig,
    fallback: Option<JudgeOverride>,
    timeout: Duration,
    expiry: Expiry,
    stop: watch::Sender<Option<String>>,
    running: Arc<Mutex<Option<ProcessIdentity>>>,
}

fn unavailable(error: impl ToString) -> JudgeError {
    JudgeError::Unavailable(error.to_string())
}

impl SudoJudge {
    pub fn new(config: JudgeConfig, timeout: Duration) -> Self {
        Self::with_sudo(SUDO_BIN_PATH.into(), config, timeout)
    }

    /// Runs `sudo` from another path, which has to take the same arguments.
    pub fn with_sudo(sudo: PathBuf, config: JudgeConfig, timeout: Duration) -> Self {
        Self {
            sudo,
            config,
            fallback: None,
            timeout,
            expiry: Arc::new(move || Box::pin(tokio::time::sleep(timeout))),
            stop: watch::Sender::new(None),
            running: Arc::default(),
        }
    }

    /// Replaces the clock of the time limit.
    #[must_use]
    pub fn with_expiry(self, expiry: Expiry) -> Self {
        Self { expiry, ..self }
    }

    /// Sets the model of [`JudgeProfile::Fallback`].
    #[must_use]
    pub fn with_fallback(self, fallback: Option<JudgeOverride>) -> Self {
        Self { fallback, ..self }
    }

    fn model_choice(&self, profile: JudgeProfile) -> Result<JudgeOverride, JudgeError> {
        match profile {
            JudgeProfile::Primary => Ok(self.config.model_choice()),
            JudgeProfile::Fallback => self
                .fallback
                .clone()
                .ok_or_else(|| unavailable("no fallback judge is configured")),
        }
    }

    fn checkout(&self) -> PathBuf {
        self.config.exchange_dir.join("checkout")
    }

    fn argv(
        &self,
        request: &JudgeRequest,
        choice: &JudgeOverride,
        schema_file: &Path,
    ) -> Result<Vec<OsString>, JudgeError> {
        let JudgeConfig { user, home, .. } = &self.config;
        let JudgeOverride {
            harness,
            model,
            effort,
            command,
        } = choice;
        let checkout = self.checkout();
        let driver = driver_for(*harness);
        let credentials = HashMap::new();
        let (program, args) = driver
            .build_readonly_invocation(&ReadonlyRequest {
                workspace_dir: &checkout,
                home,
                credential_env: &credentials,
                model,
                effort: effort.as_deref(),
                command: command.as_deref(),
                resume_session_id: None,
                tools: ReadonlyTools::Review {
                    git_commands: JUDGE_GIT_COMMANDS,
                },
                schema_json: request.role.schema(),
                schema_file,
                result_file: None,
            })
            .map_err(JudgeError::Unavailable)?;
        let ambient = HashMap::from([
            ("PATH".to_owned(), JUDGE_PATH.to_owned()),
            ("LANG".to_owned(), "C.UTF-8".to_owned()),
        ]);
        let env = driver.build_scrubbed_env(&ambient, home, &credentials);
        let mut argv: Vec<OsString> = ["-n", "-H", "-u", user, "--", ENV_BIN, "-i", "-C"]
            .map(OsString::from)
            .to_vec();
        argv.push(checkout.clone().into());
        argv.extend(
            env.iter()
                .map(|(key, value)| format!("{key}={}", value.expose_secret()).into()),
        );
        // Git refuses a repository of another account unless a command-scope setting names it.
        argv.extend(
            [
                "GIT_CONFIG_COUNT=1".to_owned(),
                "GIT_CONFIG_KEY_0=safe.directory".to_owned(),
                format!("GIT_CONFIG_VALUE_0={}", checkout.display()),
                "GIT_OPTIONAL_LOCKS=0".to_owned(),
            ]
            .map(OsString::from),
        );
        // `env` takes every operand with a `=` as an assignment, and a `--` after the first one as
        // the program. `nice` runs a path with a `=` and accepts `--` before it.
        argv.extend([NICE_BIN, "-n", "0", "--"].map(OsString::from));
        argv.push(program.into());
        argv.extend(args.into_iter().map(OsString::from));
        Ok(argv)
    }

    async fn git(&self, args: &[&str]) -> Result<(), JudgeError> {
        let mut command = Command::new("git");
        command
            .args(["-c", "core.hooksPath=/dev/null", "-c", "gc.auto=0", "-C"])
            .arg(self.checkout())
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .kill_on_drop(true);
        let output = tokio::time::timeout(GIT_TIMEOUT, command.output())
            .await
            .map_err(|_| unavailable("git timed out"))?
            .map_err(unavailable)?;
        if output.status.success() {
            return Ok(());
        }
        let verb = args.first().copied().unwrap_or_default();
        Err(unavailable(format!("git {verb} failed: {}", output.status)))
    }

    async fn pin_checkout(&self, source: &Path, commit: &str) -> Result<(), JudgeError> {
        if !foreman_protocol::is_sha40(commit) {
            return Err(unavailable("the commit is not a full SHA"));
        }
        let checkout = self.checkout();
        std::fs::create_dir_all(&checkout).map_err(unavailable)?;
        if !checkout.join(".git").is_dir() {
            self.git(&["init", "--quiet"]).await?;
        }
        let source = source.to_string_lossy();
        self.git(&["fetch", "--quiet", "--no-tags", "--", &source, commit])
            .await?;
        self.git(&["checkout", "--quiet", "--force", "--detach", commit])
            .await?;
        self.git(&["clean", "--quiet", "-ffdx"]).await?;
        let exchange = self.config.exchange_dir.clone();
        tokio::task::spawn_blocking(move || share_read_only(&exchange))
            .await
            .map_err(unavailable)?
            .map_err(unavailable)
    }

    async fn execute(&self, request: JudgeRequest) -> Result<Value, JudgeError> {
        let choice = self.model_choice(request.profile)?;
        let mut schema_file = tempfile::Builder::new()
            .prefix("schema-")
            .suffix(".json")
            .permissions(Permissions::from_mode(0o644))
            .tempfile_in(&self.config.exchange_dir)
            .map_err(unavailable)?;
        schema_file
            .write_all(request.role.schema().as_bytes())
            .map_err(unavailable)?;
        schema_file
            .as_file()
            .set_permissions(Permissions::from_mode(0o644))
            .map_err(unavailable)?;
        let driver = driver_for(choice.harness);
        let mut command = Command::new(&self.sudo);
        command.args(self.argv(&request, &choice, schema_file.path())?);
        let prompt = request.role.prompt(&request.context);
        let stdin = driver.encode_stdin(&prompt);
        let stdout = self.supervise(command, stdin, request.on_spawn).await?;
        let output = CapturedOutput {
            stdout: &stdout,
            result_file: None,
        };
        driver
            .parse_structured_output(output)
            .map(|answer| Value::Object(answer.value))
            .map_err(JudgeError::InvalidAnswer)
    }

    async fn supervise(
        &self,
        command: Command,
        stdin: Vec<u8>,
        on_spawn: OnSpawn,
    ) -> Result<Vec<u8>, JudgeError> {
        let options = IsolatedSubprocessOptions {
            stdin_bytes: Some(stdin),
            max_stdout_bytes: MAX_STDOUT_BYTES,
            max_stderr_bytes: MAX_STDERR_BYTES,
            timeout: self.timeout * 2,
            cancel_grace: Duration::ZERO,
            drain_policy: OutputDrainPolicy::Fixed {
                timeout: Duration::from_secs(2),
                collect_on_timeout: false,
            },
        };
        let (cancel, mut cancelled) = watch::channel(None);
        let (spawned, mut spawns) = mpsc::unbounded_channel();
        let running = Arc::clone(&self.running);
        let child = run_isolated_subprocess_with_spawn(
            command,
            options,
            Some(&mut cancelled),
            move |pid| {
                if let Ok(start_time_ns) = process_start_time_ns(pid) {
                    let process = ProcessIdentity {
                        pid,
                        pgid: pid,
                        start_time_ns,
                    };
                    *running.lock().unwrap_or_else(PoisonError::into_inner) = Some(process);
                    let _ = spawned.send(process);
                }
            },
        );
        let mut child = Box::pin(child);
        let mut stop = self.stop.subscribe();
        let mut deadline = (self.expiry)();
        let failure = loop {
            tokio::select! {
                biased;
                () = async { let _ = stop.wait_for(Option::is_some).await; } => break JudgeError::Stopped,
                Some(process) = spawns.recv() => on_spawn(process).await,
                () = &mut deadline => break JudgeError::TimedOut,
                outcome = &mut child => {
                    self.record_and_kill(&mut spawns, &on_spawn).await?;
                    self.forget();
                    return finished(outcome.map_err(unavailable)?);
                }
            }
        };
        let killed = self.record_and_kill(&mut spawns, &on_spawn).await;
        cancel.send_replace(Some("stopped".to_owned()));
        let _ = child.await;
        killed?;
        self.forget();
        Err(failure)
    }

    async fn record_and_kill(
        &self,
        spawns: &mut mpsc::UnboundedReceiver<ProcessIdentity>,
        on_spawn: &OnSpawn,
    ) -> Result<(), JudgeError> {
        if let Ok(process) = spawns.try_recv() {
            on_spawn(process).await;
        }
        self.kill_running().await
    }

    fn forget(&self) {
        *self.running.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    async fn kill_running(&self) -> Result<(), JudgeError> {
        let running = *self.running.lock().unwrap_or_else(PoisonError::into_inner);
        match running {
            Some(process) => self.kill_group(process).await,
            None => Ok(()),
        }
    }

    /// Repeats the signal until the group is gone, because `sudo` refuses it with `EPERM` while it
    /// still drops its privileges.
    async fn kill_group(&self, process: ProcessIdentity) -> Result<(), JudgeError> {
        let ended = async {
            while !is_gone(process)? {
                if let Err(error) = self.signal_group(process).await {
                    tracing::warn!(%error, "could not signal the judge");
                }
                tokio::time::sleep(KILL_INTERVAL).await;
            }
            Ok(())
        };
        tokio::time::timeout(KILL_TIMEOUT, ended)
            .await
            .unwrap_or_else(|_| Err(JudgeError::StillRunning("it survived SIGKILL".into())))
    }

    /// Only the judge account may signal its processes, so `sudo` runs `kill` as that account.
    async fn signal_group(&self, process: ProcessIdentity) -> Result<(), JudgeError> {
        let (_, argv) = build_sudo_signal_argv(
            &self.config.user,
            &SudoSignalAuthority::default(),
            libc::SIGKILL,
            SignalTarget::ProcessGroup(process.pgid),
        )
        .map_err(unavailable)?;
        let mut command = Command::new(&self.sudo);
        command.args(argv).kill_on_drop(true);
        let output = tokio::time::timeout(SIGNAL_TIMEOUT, command.output())
            .await
            .map_err(|_| unavailable("the kill helper timed out"))?
            .map_err(unavailable)?;
        if output.status.success() {
            Ok(())
        } else {
            Err(unavailable(format!("the kill helper: {}", output.status)))
        }
    }
}

fn is_gone(process: ProcessIdentity) -> Result<bool, JudgeError> {
    list_live_pgid_members(process.pgid, process.start_time_ns)
        .map(|members| members.is_empty())
        .map_err(|error| JudgeError::StillRunning(error.to_string()))
}

fn finished(outcome: SubprocessOutcome) -> Result<Vec<u8>, JudgeError> {
    match outcome {
        SubprocessOutcome::Exited {
            status,
            stdout,
            stdout_truncated: false,
            ..
        } if status.success() => Ok(stdout),
        SubprocessOutcome::Exited { status, .. } if !status.success() => {
            Err(unavailable(format!("the judge ended with {status}")))
        }
        SubprocessOutcome::Exited { .. } => {
            Err(JudgeError::InvalidAnswer("the output is oversized".into()))
        }
        SubprocessOutcome::TimedOut { .. } => Err(JudgeError::TimedOut),
        SubprocessOutcome::Cancelled(_) => Err(JudgeError::Stopped),
    }
}

/// Grants read access below `dir` and removes every write access of others.
fn share_read_only(dir: &Path) -> std::io::Result<()> {
    let metadata = std::fs::symlink_metadata(dir)?;
    if metadata.is_symlink() {
        return Ok(());
    }
    let mode = metadata.permissions().mode();
    let execute = if metadata.is_dir() || mode & 0o100 != 0 {
        0o755
    } else {
        0o644
    };
    if mode & 0o777 != execute {
        std::fs::set_permissions(dir, Permissions::from_mode(execute))?;
    }
    if metadata.is_dir() {
        for entry in std::fs::read_dir(dir)? {
            share_read_only(&entry?.path())?;
        }
    }
    Ok(())
}

impl JudgeRunner for SudoJudge {
    fn run(
        &self,
        request: JudgeRequest,
        source: PathBuf,
    ) -> BoxFuture<'_, Result<Value, JudgeError>> {
        Box::pin(async move {
            if self.stop.borrow().is_some() {
                return Err(JudgeError::Stopped);
            }
            self.pin_checkout(&source, &request.commit).await?;
            self.execute(request).await
        })
    }

    fn stop(&self) -> BoxFuture<'_, Result<(), JudgeError>> {
        Box::pin(async move {
            self.stop.send_replace(Some("emergency stop".to_owned()));
            self.kill_running().await
        })
    }

    fn kill_leftover(&self, process: ProcessIdentity) -> BoxFuture<'_, Result<(), JudgeError>> {
        Box::pin(self.kill_group(process))
    }
}
