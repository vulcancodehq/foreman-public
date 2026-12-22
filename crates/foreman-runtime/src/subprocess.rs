//! Shared isolated subprocess primitives for sidecar daemons (`reviewerd`, `qad`, `diagd`):
//! `setsid(2)`, drop-safe [`PgidKillGuard`], bounded EOF pipe draining, and scrubbed env.

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use foreman_protocol::models::CLAUDE_CODE_TMPDIR_ENV;
use nix::sys::signal::killpg;
use nix::unistd::{Pid, setsid};
use secrecy::{ExposeSecret, SecretString};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout_at};

use crate::process::{child_exited_unreaped, posix_signal, process_group_is_idle};

pub use foreman_protocol::ALLOWED_AI_CREDENTIAL_ENV;
pub use foreman_protocol::models::{
    ALLOWED_BASE_ENV, CLAUDE_SUBPROCESS_ENV_SCRUB_KEY, FORBIDDEN_PREFIXES, is_forbidden_env_key,
};

pub fn is_allowed_credential_env_key(
    key: &str,
    allowed: &[&str],
    forbidden_prefixes: &[&str],
) -> bool {
    allowed.contains(&key) && !is_forbidden_env_key(key, forbidden_prefixes)
}

/// Allowlist-based scrubbed subprocess environment builder.
#[derive(Debug, Clone, Copy)]
pub struct ScrubbedEnvBuilder<'a> {
    pub base_allowlist: &'a [&'a str],
    pub credential_allowlist: &'a [&'a str],
    pub forbidden_prefixes: &'a [&'a str],
    pub claude_env_scrub: bool,
}

impl ScrubbedEnvBuilder<'static> {
    /// Standard allowlist for AI CLI backends (`claude` / `codex` / `agy`) in `reviewerd` and `qad`.
    pub const fn ai_backend() -> Self {
        Self {
            base_allowlist: ALLOWED_BASE_ENV,
            credential_allowlist: ALLOWED_AI_CREDENTIAL_ENV,
            forbidden_prefixes: FORBIDDEN_PREFIXES,
            claude_env_scrub: true,
        }
    }
}

impl ScrubbedEnvBuilder<'_> {
    /// Copies `base_allowlist` keys, sets explicit `HOME`, merges allowlisted credentials,
    /// and forces `CLAUDE_CODE_SUBPROCESS_ENV_SCRUB=1` last when enabled.
    pub fn build(
        &self,
        base_env: &HashMap<String, String>,
        home: &Path,
        credential_env: &HashMap<String, SecretString>,
    ) -> BTreeMap<String, SecretString> {
        let mut env = BTreeMap::new();
        for &key in self.base_allowlist {
            if let Some(val) = base_env.get(key) {
                env.insert(key.to_owned(), SecretString::from(val.clone()));
            }
        }
        env.insert(
            "HOME".to_owned(),
            SecretString::from(home.to_string_lossy().into_owned()),
        );
        self.add_credentials(&mut env, credential_env);
        if self.claude_env_scrub {
            if let Some(tmpdir) = env.get("TMPDIR") {
                env.insert(CLAUDE_CODE_TMPDIR_ENV.to_owned(), tmpdir.clone());
            }
            env.insert(
                CLAUDE_SUBPROCESS_ENV_SCRUB_KEY.to_owned(),
                SecretString::from("1".to_owned()),
            );
        }
        env
    }
    fn add_credentials(
        &self,
        env: &mut BTreeMap<String, SecretString>,
        credential_env: &HashMap<String, SecretString>,
    ) {
        for (key, value) in credential_env
            .iter()
            .filter(|(k, _)| self.allows_credential(k))
        {
            if value.expose_secret().trim().is_empty() {
                tracing::debug!(%key, "skipped blank credential env value before subprocess spawn");
                continue;
            }
            env.insert(key.clone(), value.clone());
        }
    }

    fn allows_credential(&self, key: &str) -> bool {
        let allowed =
            is_allowed_credential_env_key(key, self.credential_allowlist, self.forbidden_prefixes);
        if !allowed {
            tracing::warn!(%key, "stripped non-allowlisted credential env key before subprocess spawn");
        }
        allowed
    }
}

/// Applies `env_clear()` and injects every entry of a scrubbed secret env map.
pub fn apply_secret_env(cmd: &mut Command, env: &BTreeMap<String, SecretString>) {
    cmd.env_clear();
    for (k, v) in env {
        cmd.env(k, v.expose_secret());
    }
}

/// Isolates `cmd` into a new POSIX session and process group via `setsid(2)` in `pre_exec`.
pub fn configure_setsid(cmd: &mut Command) {
    // SAFETY: `setsid(2)` is async-signal-safe and isolates the subprocess group.
    unsafe {
        cmd.pre_exec(|| setsid().map(drop).map_err(io::Error::from));
    }
}

/// Returns the isolated process group ID (`> 1`) for a `setsid(2)` child process.
pub fn child_pgid(child: &Child) -> Option<i32> {
    child
        .id()
        .and_then(|id| i32::try_from(id).ok())
        .filter(|&pg| pg > 1)
}

/// Signals an isolated process group whose leader the caller keeps unreaped.
pub(crate) fn kill_pgid(pgid: Option<i32>, sig: libc::c_int) -> bool {
    let Some(pg) = pgid.filter(|&p| p > 1) else {
        return false;
    };
    posix_signal(sig)
        .and_then(|sig| killpg(Pid::from_raw(pg), sig))
        .is_ok()
}

async fn wait_group_idle(pg: i32) {
    while kill_pgid(Some(pg), 0) {
        // Zombie members can keep killpg(0) succeeding after all live members have gone.
        let empty = tokio::task::spawn_blocking(move || process_group_is_idle(pg as u32))
            .await
            .is_ok_and(|result| matches!(result, Ok(true)));
        if empty {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Sends `SIGKILL` on drop while the caller still owns the unreaped group leader.
pub struct PgidKillGuard(Option<i32>);

impl PgidKillGuard {
    pub fn new(pgid: Option<i32>) -> Self {
        Self(pgid.filter(|&p| p > 1))
    }

    pub fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for PgidKillGuard {
    fn drop(&mut self) {
        if let Some(pg) = self.0
            && child_exited_unreaped(Pid::from_raw(pg)).is_ok()
        {
            kill_pgid(Some(pg), libc::SIGKILL);
        }
    }
}

async fn cleanup_owned_group(pg: i32, grace: Duration) -> bool {
    let grace_expired = !grace.is_zero()
        && kill_pgid(Some(pg), libc::SIGTERM)
        && tokio::time::timeout(grace, wait_group_idle(pg))
            .await
            .is_err();
    let killed = kill_pgid(Some(pg), libc::SIGKILL);
    if killed && grace_expired {
        let _ =
            tokio::time::timeout(grace.min(Duration::from_millis(500)), wait_group_idle(pg)).await;
    }
    killed
}

/// Checks child exit without giving up the PID that anchors its process group.
pub fn child_has_exited(child: &Child) -> io::Result<bool> {
    match child.id() {
        Some(pid) => child_exited_unreaped(Pid::from_raw(pid as i32)).map_err(io::Error::from),
        None => Ok(true),
    }
}

/// Waits for child exit without reaping its process group leader.
pub async fn wait_for_child_exit(child: &Child) -> io::Result<()> {
    let mut sigchld = signal(SignalKind::child())?;
    while !child_has_exited(child)? {
        sigchld
            .recv()
            .await
            .ok_or_else(|| io::Error::other("SIGCHLD stream closed"))?;
    }
    Ok(())
}

/// Terminates the isolated child and its group before reaping the leader.
pub async fn terminate_process_group(child: &mut Child, pgid: Option<i32>, grace: Duration) {
    let killed_group = match pgid {
        Some(pg) if child_pgid(child) == Some(pg) && child_has_exited(child).is_ok() => {
            cleanup_owned_group(pg, grace).await
        }
        _ => false,
    };
    if !killed_group {
        let _ = child.start_kill();
    }
    let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
}

/// Drains `pipe` to EOF while retaining at most `max_bytes` (preventing full-pipe child deadlocks).
pub async fn drain_bounded_to_eof<R: AsyncRead + Unpin>(pipe: R, max_bytes: usize) -> Vec<u8> {
    read_bounded_to_end(pipe, max_bytes).await.0
}

type BoundedOutput = (Vec<u8>, bool);

async fn read_bounded_to_end<R: AsyncRead + Unpin>(mut pipe: R, max_bytes: usize) -> BoundedOutput {
    let mut retained = Vec::new();
    let mut truncated = false;
    let mut chunk = [0u8; 8192];
    while let Ok(n) = pipe.read(&mut chunk).await {
        if n == 0 {
            break;
        }
        let take = n.min(max_bytes.saturating_sub(retained.len()));
        retained.extend_from_slice(&chunk[..take]);
        truncated |= take < n;
    }
    (retained, truncated)
}

fn spawn_drain_bounded<R: AsyncRead + Unpin + Send + 'static>(
    pipe: Option<R>,
    max_bytes: usize,
) -> JoinHandle<BoundedOutput> {
    tokio::spawn(async move {
        match pipe {
            Some(p) => read_bounded_to_end(p, max_bytes).await,
            None => BoundedOutput::default(),
        }
    })
}

/// Post-exit / post-timeout pipe-draining strategy for [`run_isolated_subprocess`].
#[derive(Debug, Clone, Copy)]
pub enum OutputDrainPolicy {
    UntilDeadline,
    Fixed {
        timeout: Duration,
        collect_on_timeout: bool,
    },
}

pub struct IsolatedSubprocessOptions {
    pub stdin_bytes: Option<Vec<u8>>,
    pub max_stdout_bytes: usize,
    pub max_stderr_bytes: usize,
    pub timeout: Duration,
    pub cancel_grace: Duration,
    pub drain_policy: OutputDrainPolicy,
}

pub enum SubprocessOutcome {
    Exited {
        status: ExitStatus,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
        /// At least one stdout byte exceeded the capture limit.
        stdout_truncated: bool,
        /// At least one stderr byte exceeded the capture limit.
        stderr_truncated: bool,
    },
    TimedOut {
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    },
    Cancelled(String),
}

async fn wait_for_cancel(cancel_rx: Option<&mut watch::Receiver<Option<String>>>) -> String {
    let Some(rx) = cancel_rx else {
        return std::future::pending().await;
    };
    loop {
        if let Some(reason) = rx.borrow().clone() {
            return reason;
        }
        if rx.changed().await.is_err() {
            return std::future::pending().await;
        }
    }
}

struct AbortOnDrop<T>(Option<JoinHandle<T>>);

impl<T> AbortOnDrop<T> {
    fn new(handle: JoinHandle<T>) -> Self {
        Self(Some(handle))
    }

    fn abort(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }

    async fn join_or_default(&mut self) -> T
    where
        T: Default,
    {
        let Some(handle) = self.0.as_mut() else {
            return T::default();
        };
        let val = handle.await.unwrap_or_default();
        self.0 = None;
        val
    }
}

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.abort();
    }
}

async fn join_pipes_fixed(
    stdout_task: &mut AbortOnDrop<BoundedOutput>,
    stderr_task: &mut AbortOnDrop<BoundedOutput>,
    timeout: Duration,
) -> (BoundedOutput, BoundedOutput) {
    let mut out = BoundedOutput::default();
    let mut err = BoundedOutput::default();
    let _ = timeout_at(Instant::now() + timeout, async {
        tokio::join!(async { out = stdout_task.join_or_default().await }, async {
            err = stderr_task.join_or_default().await
        },);
    })
    .await;
    stdout_task.abort();
    stderr_task.abort();
    (out, err)
}

/// Runs `cmd` in a `setsid(2)` session with drop-safe [`PgidKillGuard`], optional async stdin,
/// bounded stdout/stderr drains, deadline enforcement, and cooperative cancellation.
pub async fn run_isolated_subprocess(
    cmd: Command,
    opts: IsolatedSubprocessOptions,
    cancel_rx: Option<&mut watch::Receiver<Option<String>>>,
) -> io::Result<SubprocessOutcome> {
    run_isolated_subprocess_with_spawn(cmd, opts, cancel_rx, |_| {}).await
}

/// Calls `on_spawn` with the isolated child's PID once its drop guard is installed.
pub async fn run_isolated_subprocess_with_spawn(
    mut cmd: Command,
    mut opts: IsolatedSubprocessOptions,
    cancel_rx: Option<&mut watch::Receiver<Option<String>>>,
    on_spawn: impl FnOnce(u32),
) -> io::Result<SubprocessOutcome> {
    if let Some(reason) = cancel_rx.as_ref().and_then(|rx| rx.borrow().clone()) {
        return Ok(SubprocessOutcome::Cancelled(reason));
    }
    cmd.kill_on_drop(true)
        .stdin(if opts.stdin_bytes.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_setsid(&mut cmd);

    let deadline = Instant::now()
        .checked_add(opts.timeout)
        .unwrap_or_else(|| Instant::now() + Duration::from_secs(3600));
    let (mut child, pgid, mut guard) = spawn_guarded(&mut cmd, on_spawn)?;
    let mut stdin_task = opts
        .stdin_bytes
        .take()
        .and_then(|bytes| spawn_stdin(&mut child, bytes));
    let mut stdout_task = AbortOnDrop::new(spawn_drain_bounded(
        child.stdout.take(),
        opts.max_stdout_bytes,
    ));
    let mut stderr_task = AbortOnDrop::new(spawn_drain_bounded(
        child.stderr.take(),
        opts.max_stderr_bytes,
    ));

    let event = tokio::select! {
        biased;
        reason = wait_for_cancel(cancel_rx) => Err(Some(reason)),
        () = tokio::time::sleep_until(deadline) => Err(None),
        res = wait_for_child_exit(&child) => Ok(res),
    };
    if let Some(t) = stdin_task.as_mut() {
        t.abort();
    }

    match event {
        Err(Some(reason)) => {
            terminate_process_group(&mut child, pgid, opts.cancel_grace).await;
            guard.disarm();
            stdout_task.abort();
            stderr_task.abort();
            Ok(SubprocessOutcome::Cancelled(reason))
        }
        Err(None) => {
            terminate_process_group(&mut child, pgid, opts.cancel_grace).await;
            guard.disarm();
            let ((stdout, _), (stderr, _)) = match opts.drain_policy {
                OutputDrainPolicy::Fixed {
                    timeout,
                    collect_on_timeout: true,
                } => join_pipes_fixed(&mut stdout_task, &mut stderr_task, timeout).await,
                _ => {
                    stdout_task.abort();
                    stderr_task.abort();
                    (BoundedOutput::default(), BoundedOutput::default())
                }
            };
            Ok(SubprocessOutcome::TimedOut { stdout, stderr })
        }
        Ok(exit_observed) => {
            exit_observed?;
            let status = reap_subprocess(&mut child, &mut guard, pgid, &opts, deadline).await?;
            collect_subprocess_output(
                status,
                &mut stdout_task,
                &mut stderr_task,
                opts.drain_policy,
                deadline,
            )
            .await
        }
    }
}

fn spawn_guarded(
    cmd: &mut Command,
    on_spawn: impl FnOnce(u32),
) -> io::Result<(Child, Option<i32>, PgidKillGuard)> {
    let child = cmd.spawn()?;
    let pgid = child_pgid(&child);
    let guard = PgidKillGuard::new(pgid);
    if let Some(pid) = child.id() {
        on_spawn(pid);
    }
    Ok((child, pgid, guard))
}

fn spawn_stdin(child: &mut Child, bytes: Vec<u8>) -> Option<AbortOnDrop<()>> {
    let mut stdin = child.stdin.take()?;
    Some(AbortOnDrop::new(tokio::spawn(async move {
        let _ = stdin.write_all(&bytes).await;
        let _ = stdin.shutdown().await;
    })))
}

async fn reap_subprocess(
    child: &mut Child,
    guard: &mut PgidKillGuard,
    pgid: Option<i32>,
    opts: &IsolatedSubprocessOptions,
    deadline: Instant,
) -> io::Result<ExitStatus> {
    let reap_grace = match opts.drain_policy {
        OutputDrainPolicy::UntilDeadline => {
            let remaining = deadline.saturating_duration_since(Instant::now());
            (remaining / 2).min(opts.cancel_grace)
        }
        OutputDrainPolicy::Fixed { .. } => opts.cancel_grace,
    };
    if let Some(pg) = pgid {
        cleanup_owned_group(pg, reap_grace.min(Duration::from_millis(500))).await;
    }
    guard.disarm();
    child.wait().await
}

async fn collect_subprocess_output(
    status: ExitStatus,
    stdout_task: &mut AbortOnDrop<BoundedOutput>,
    stderr_task: &mut AbortOnDrop<BoundedOutput>,
    drain_policy: OutputDrainPolicy,
    deadline: Instant,
) -> io::Result<SubprocessOutcome> {
    let ((stdout, stdout_truncated), (stderr, stderr_truncated)) = match drain_policy {
        OutputDrainPolicy::UntilDeadline => match timeout_at(deadline, async {
            tokio::join!(stdout_task.join_or_default(), stderr_task.join_or_default())
        })
        .await
        {
            Ok(output) => output,
            Err(_) => {
                return Ok(SubprocessOutcome::TimedOut {
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                });
            }
        },
        OutputDrainPolicy::Fixed { timeout, .. } => {
            join_pipes_fixed(stdout_task, stderr_task, timeout).await
        }
    };
    Ok(SubprocessOutcome::Exited {
        status,
        stdout,
        stderr,
        stdout_truncated,
        stderr_truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bounded_capture_reports_discarded_bytes_and_drains_to_eof() {
        let output = [b'x'; 16 * 1024];
        for (limit, expected_truncated) in [
            (0, true),
            (output.len() - 1, true),
            (output.len(), false),
            (output.len() + 1, false),
        ] {
            let mut pipe = output.as_slice();
            let (retained, truncated) = read_bounded_to_end(&mut pipe, limit).await;
            assert_eq!(retained, output[..limit.min(output.len())]);
            assert_eq!(truncated, expected_truncated, "limit {limit}");
            assert!(pipe.is_empty());
        }
    }

    #[test]
    fn scrubbed_env_builder_allows_google_agy_credentials_and_blocks_forbidden_prefixes() {
        let mut base = HashMap::new();
        base.insert("PATH".into(), "/usr/bin".into());
        base.insert("GITHUB_TOKEN".into(), "ghs_leaked".into());
        base.insert("CLAUDE_CODE_TMPDIR".into(), "/spoofed-tmpdir".into());
        let mut creds = HashMap::new();
        for &key in ALLOWED_AI_CREDENTIAL_ENV {
            creds.insert(key.to_owned(), SecretString::from(format!("val-{key}")));
        }
        creds.insert("GITHUB_TOKEN".into(), SecretString::from("bad"));
        creds.insert("LD_PRELOAD".into(), SecretString::from("/tmp/x.so"));
        creds.insert("UNKNOWN_SECRET".into(), SecretString::from("nope"));

        let env = ScrubbedEnvBuilder::ai_backend().build(&base, Path::new("/tmp/reviewer"), &creds);
        for &key in ALLOWED_AI_CREDENTIAL_ENV {
            assert!(env.contains_key(key), "missing allowed key {key}");
        }
        let blank_creds = HashMap::from([
            ("GEMINI_API_KEY".to_owned(), SecretString::from("   ")),
            ("OPENAI_API_KEY".to_owned(), SecretString::from("")),
        ]);
        base.insert("TMPDIR".into(), "/private-tmpdir".into());
        let blank_env =
            ScrubbedEnvBuilder::ai_backend().build(&base, Path::new("/tmp/reviewer"), &blank_creds);
        assert!(!blank_env.contains_key("GEMINI_API_KEY"));
        assert!(!blank_env.contains_key("OPENAI_API_KEY"));
        assert!(!env.contains_key("CLAUDE_CODE_TMPDIR"));
        assert_eq!(
            blank_env["CLAUDE_CODE_TMPDIR"].expose_secret(),
            "/private-tmpdir"
        );
        assert!(!env.contains_key("GITHUB_TOKEN"));
        assert!(!env.contains_key("LD_PRELOAD"));
        assert!(!env.contains_key("UNKNOWN_SECRET"));
        assert_eq!(
            env.get(CLAUDE_SUBPROCESS_ENV_SCRUB_KEY)
                .map(ExposeSecret::expose_secret),
            Some("1")
        );
    }

    #[test]
    fn kill_pgid_refuses_unsafe_targets() {
        assert!(!kill_pgid(None, libc::SIGTERM));
        assert!(!kill_pgid(Some(0), libc::SIGTERM));
        assert!(!kill_pgid(Some(1), libc::SIGTERM));
        assert!(!kill_pgid(Some(-5), libc::SIGTERM));
    }
}
