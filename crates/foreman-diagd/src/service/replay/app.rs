use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::{self, DirBuilder};
use std::io;
use std::net::TcpListener;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use foreman_protocol::RpcError;
use foreman_protocol::diag::VisualState;
use foreman_runtime::subprocess::{
    IsolatedSubprocessOptions, OutputDrainPolicy, PgidKillGuard, SubprocessOutcome, child_pgid,
    run_isolated_subprocess, terminate_process_group, wait_for_child_exit,
};
use tokio::io::AsyncReadExt;
use tokio::process::{Child, ChildStderr, Command};
use tokio::task::JoinSet;
use tokio::time::{Instant, timeout};
use uuid::Uuid;

use super::super::{check::frozen_setup, jobs::Cancellation};
use super::{check_cancelled, err};
use crate::config::DiagConfig;
use crate::recipe::{CheckEntry, ChecksRecipe, build_scrubbed_command_env};
use crate::rpc::{ERR_CANCELLED, ERR_INTERNAL, ERR_RECIPE_INVALID, ERR_WORKSPACE_ERROR};
use crate::workspace::WorkspaceLease;

const MAX_STDERR_TAIL: usize = 8192;

pub(in crate::service) fn cleanup_budget(grace: Duration) -> Duration {
    Duration::from_secs(30).max(grace)
}

pub(super) struct ReplayApp(Option<AppSession>);

impl ReplayApp {
    pub(super) async fn prepare(
        workspace: WorkspaceLease,
        config: &DiagConfig,
        base_env: &HashMap<String, String>,
        (job_id, recipe_dir): (&str, &Path),
        cleanup: Vec<String>,
    ) -> Result<Self, RpcError> {
        let data = ReplayData::create(config.diag_home.join("tmp"), job_id).await?;
        let port = TcpListener::bind("127.0.0.1:0").map_err(workspace_error)?;
        let port_number = port.local_addr().map_err(workspace_error)?.port();
        let origin = format!("http://127.0.0.1:{port_number}");
        let process_dirs = data.process_dirs();
        let mut env = build_scrubbed_command_env(
            base_env,
            &process_dirs.join("home"),
            &process_dirs.join("tmp"),
            &BTreeMap::new(),
        )
        .map_err(|error| err(ERR_RECIPE_INVALID, error))?;
        env.extend([
            ("QA_PORT".into(), port_number.to_string()),
            ("QA_ORIGIN".into(), origin.clone()),
            ("QA_DATA_DIR".into(), data.0.to_string_lossy().into_owned()),
            (
                "QA_RECIPE_DIR".into(),
                workspace
                    .path()
                    .join(recipe_dir)
                    .to_string_lossy()
                    .into_owned(),
            ),
        ]);
        for (key, dir) in [
            ("XDG_CACHE_HOME", "cache"),
            ("XDG_CONFIG_HOME", "config"),
            ("XDG_DATA_HOME", "data"),
            ("XDG_STATE_HOME", "state"),
        ] {
            env.insert(
                key.into(),
                process_dirs.join(dir).to_string_lossy().into_owned(),
            );
        }
        Ok(Self(Some(AppSession {
            workspace,
            data,
            port: Some(port),
            origin,
            env,
            diag_home: config.diag_home.clone(),
            grace: Duration::from_secs(config.cleanup_grace_secs),
            cleanup,
            launch: None,
        })))
    }

    pub(super) fn session(&mut self) -> Result<&mut AppSession, RpcError> {
        self.0
            .as_mut()
            .ok_or_else(|| err(ERR_INTERNAL, "replay app already closed"))
    }

    pub(super) async fn finish(mut self) -> Result<(), RpcError> {
        let session = self
            .0
            .take()
            .ok_or_else(|| err(ERR_INTERNAL, "replay app already closed"))?;
        tokio::spawn(session.finish())
            .await
            .map_err(workspace_error)?
    }
}

impl Drop for ReplayApp {
    fn drop(&mut self) {
        if let Some(session) = self.0.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(async move {
                if let Err(error) = session.finish().await {
                    tracing::warn!(reason = %error.message, "abandoned Visual QA replay cleanup failed");
                }
            });
        }
    }
}

pub(super) struct AppSession {
    launch: Option<LaunchProcess>,
    port: Option<TcpListener>,
    workspace: WorkspaceLease,
    data: ReplayData,
    origin: String,
    env: BTreeMap<String, String>,
    diag_home: PathBuf,
    grace: Duration,
    cleanup: Vec<String>,
}

impl AppSession {
    pub(super) fn workspace(&self) -> &WorkspaceLease {
        &self.workspace
    }

    pub(super) fn origin(&self) -> &str {
        &self.origin
    }

    fn command(&self, argv: &[String]) -> Command {
        let mut command = Command::new(&argv[0]);
        command
            .args(&argv[1..])
            .current_dir(self.workspace.path())
            .env_clear()
            .envs(&self.env);
        command
    }

    fn setup_command(&mut self, argv: &[String]) -> Command {
        if argv[0] == "pnpm" {
            let store = self.diag_home.join(if cfg!(target_os = "macos") {
                "Library/pnpm/store"
            } else {
                ".local/share/pnpm/store"
            });
            for key in ["pnpm_config_store_dir", "npm_config_store_dir"] {
                self.env
                    .insert(key.into(), store.to_string_lossy().into_owned());
            }
            self.command(argv)
        } else {
            let mut command = self.command(argv);
            command.env("npm_config_cache", self.diag_home.join(".npm"));
            command
        }
    }

    pub(super) async fn start(
        &mut self,
        recipe: &ChecksRecipe,
        deadline: Instant,
        cancel: &mut Cancellation,
    ) -> Result<(), RpcError> {
        check_cancelled(cancel)?;
        if !self.workspace.seed_reused() {
            let workspace = self.workspace.path().to_owned();
            let setup = tokio::task::spawn_blocking(move || setup_if_needed(&workspace))
                .await
                .map_err(workspace_error)??;
            if let Some(argv) = setup {
                execute(
                    self.setup_command(&argv),
                    "dependency setup",
                    remaining(deadline),
                    self.grace,
                    Some(cancel),
                )
                .await?;
            }
        }
        check_cancelled(cancel)?;
        if remaining(deadline).is_zero() {
            return Err(workspace_error("recipe deadline expired before launch"));
        }
        drop(self.port.take());
        let launch =
            LaunchProcess::start(self.command(&recipe.launch.argv)).map_err(workspace_error)?;
        let doctor_timeout =
            remaining(deadline).min(Duration::from_secs(recipe.launch.timeout_secs));
        let exited = tokio::select! {
            biased;
            exited = wait_for_child_exit(&launch.child) => exited,
            result = execute(self.command(&recipe.doctor.argv), "doctor", doctor_timeout, self.grace, Some(cancel)) => {
                self.launch = Some(launch);
                return result.map(drop);
            }
        };
        exited.map_err(workspace_error)?;
        let stderr = launch.stop(self.grace).await;
        Err(workspace_error(format!(
            "recipe launch exited before doctor succeeded: {stderr}"
        )))
    }

    pub(super) async fn drive(
        &self,
        check: &CheckEntry,
        state: Option<&VisualState>,
        deadline: Instant,
        cancel: &mut Cancellation,
    ) -> Result<(), RpcError> {
        let state = state.or(check.state.as_ref());
        let mut command = self.command(&check.drive.argv);
        command.envs(
            check
                .env
                .iter()
                .filter(|(key, value)| key.as_str() != "LC_ALL" || !value.trim().is_empty()),
        );
        if let Some(fixture) = &check.fixture {
            command.env("QA_FIXTURE", fixture);
        }
        if let Some(state) = state {
            command
                .env("QA_SCENARIO", &state.scenario)
                .env("QA_STATE", &state.id);
        }
        let output = execute(
            command,
            "drive",
            remaining(deadline),
            self.grace,
            Some(cancel),
        )
        .await?;
        if let Some(state) = state
            && serde_json::from_slice::<VisualState>(&output).as_ref().ok() != Some(state)
        {
            return Err(workspace_error(format!(
                "recipe drive did not confirm the requested state for {}",
                check.id
            )));
        }
        Ok(())
    }

    async fn finish(mut self) -> Result<(), RpcError> {
        drop(self.port.take());
        if let Some(launch) = self.launch.take() {
            launch.stop(self.grace).await;
        }
        let result = execute(
            self.command(&self.cleanup),
            "cleanup",
            cleanup_budget(self.grace),
            self.grace,
            None,
        )
        .await;
        let data = self.data.reclaim();
        let workspace = self.workspace.reclaim().map_err(workspace_error);
        result.and(data).and(workspace)
    }
}

fn remaining(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}

fn workspace_error(error: impl std::fmt::Display) -> RpcError {
    err(ERR_WORKSPACE_ERROR, error)
}

fn setup_if_needed(workspace: &Path) -> Result<Option<Vec<String>>, RpcError> {
    match fs::symlink_metadata(workspace.join("node_modules")) {
        Ok(metadata) if metadata.is_dir() => Ok(None),
        Ok(_) => Err(workspace_error("node_modules must be a directory")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => frozen_setup(workspace),
        Err(error) => Err(workspace_error(error)),
    }
}

async fn execute(
    command: Command,
    step: &str,
    budget: Duration,
    grace: Duration,
    cancel: Option<&mut Cancellation>,
) -> Result<Vec<u8>, RpcError> {
    if budget.is_zero() {
        return Err(workspace_error(format!("recipe {step} timed out")));
    }
    let opts = IsolatedSubprocessOptions {
        stdin_bytes: None,
        max_stdout_bytes: 64 * 1024,
        max_stderr_bytes: 64 * 1024,
        timeout: budget,
        cancel_grace: grace,
        drain_policy: OutputDrainPolicy::Fixed {
            timeout: Duration::from_secs(2),
            collect_on_timeout: true,
        },
    };
    match run_isolated_subprocess(command, opts, cancel)
        .await
        .map_err(|error| workspace_error(format!("recipe {step}: {error}")))?
    {
        SubprocessOutcome::Exited { status, stdout, .. } if status.success() => Ok(stdout),
        SubprocessOutcome::Exited { status, stderr, .. } => Err(workspace_error(format!(
            "recipe {step} exited with {status}: {}",
            String::from_utf8_lossy(&stderr).trim(),
        ))),
        SubprocessOutcome::TimedOut { .. } => {
            Err(workspace_error(format!("recipe {step} timed out")))
        }
        SubprocessOutcome::Cancelled(reason) => Err(err(ERR_CANCELLED, reason)),
    }
}

struct LaunchProcess {
    guard: PgidKillGuard,
    child: Child,
    pgid: Option<i32>,
    stderr: JoinSet<Vec<u8>>,
}

impl LaunchProcess {
    fn start(mut command: Command) -> io::Result<Self> {
        let mut child = command
            .kill_on_drop(true)
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        let pgid = child_pgid(&child);
        let guard = PgidKillGuard::new(pgid);
        let mut stderr = JoinSet::new();
        if let Some(pipe) = child.stderr.take() {
            stderr.spawn(stderr_tail(pipe));
        }
        Ok(Self {
            guard,
            child,
            pgid,
            stderr,
        })
    }

    async fn stop(mut self, grace: Duration) -> String {
        terminate_process_group(&mut self.child, self.pgid, grace).await;
        self.guard.disarm();
        let tail = timeout(Duration::from_secs(1), self.stderr.join_next())
            .await
            .ok()
            .flatten()
            .and_then(Result::ok)
            .unwrap_or_default();
        String::from_utf8_lossy(&tail).trim().to_owned()
    }
}

async fn stderr_tail(mut pipe: ChildStderr) -> Vec<u8> {
    let mut buffer = [0; MAX_STDERR_TAIL];
    let mut tail = VecDeque::with_capacity(MAX_STDERR_TAIL);
    while let Ok(n) = pipe.read(&mut buffer).await {
        if n == 0 {
            break;
        }
        let overflow = (tail.len() + n).saturating_sub(MAX_STDERR_TAIL);
        tail.drain(..overflow);
        tail.extend(&buffer[..n]);
    }
    tail.into()
}

struct ReplayData(PathBuf);

impl ReplayData {
    fn process_dirs(&self) -> PathBuf {
        self.0.join(".foreman")
    }

    async fn create(tmp: PathBuf, job_id: &str) -> Result<Self, RpcError> {
        let path = tmp.join(format!("replay-data-{job_id}"));
        tokio::task::spawn_blocking(move || {
            fs::create_dir_all(tmp).map_err(workspace_error)?;
            DirBuilder::new()
                .mode(0o700)
                .create(&path)
                .map_err(workspace_error)?;
            let data = Self(path);
            let process_dirs = data.process_dirs();
            DirBuilder::new()
                .mode(0o700)
                .create(&process_dirs)
                .map_err(workspace_error)?;
            for dir in ["home", "tmp", "cache", "config", "data", "state"] {
                DirBuilder::new()
                    .mode(0o700)
                    .create(process_dirs.join(dir))
                    .map_err(workspace_error)?;
            }
            Ok(data)
        })
        .await
        .map_err(workspace_error)?
    }

    fn reclaim(mut self) -> Result<(), RpcError> {
        reclaim_data(&self.0)?;
        self.0.clear();
        Ok(())
    }
}

impl Drop for ReplayData {
    fn drop(&mut self) {
        if self.0.as_os_str().is_empty() {
            return;
        }
        if let Err(error) = reclaim_data(&self.0) {
            tracing::warn!(path = %self.0.display(), reason = %error.message, "could not reclaim Visual QA replay data");
        }
    }
}

fn reclaim_data(path: &Path) -> Result<(), RpcError> {
    let trash = path.with_file_name(format!("replay-trash-{}", Uuid::new_v4()));
    match fs::rename(path, &trash) {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(workspace_error(error)),
    }
    let reap = move || {
        if let Err(error) = fs::remove_dir_all(&trash) {
            tracing::warn!(path = %trash.display(), %error, "could not reap Visual QA replay data");
        }
    };
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        runtime.spawn_blocking(reap);
    } else {
        reap();
    }
    Ok(())
}
