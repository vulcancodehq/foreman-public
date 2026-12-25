use std::fs::Permissions;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use foreman_ipc::DEFAULT_LAUNCHD_PATH;
use foreman_ipc::server::BoxFuture;
use foreman_protocol::relay::MAX_GH_OUTPUT_BYTES;
use foreman_runtime::subprocess::{
    IsolatedSubprocessOptions, OutputDrainPolicy, SubprocessOutcome, run_isolated_subprocess,
};
use secrecy::{ExposeSecret, SecretString};
use thiserror::Error;
use tokio::process::Command;

pub struct GhOutput {
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

#[derive(Debug, Error)]
pub enum GhRunError {
    #[error("could not execute the relay's GitHub CLI")]
    Io(#[from] io::Error),
    #[error("relay GitHub CLI command timed out")]
    TimedOut,
    #[error("relay GitHub CLI output exceeds 2 MiB per stream")]
    OutputTooLarge,
}

pub trait GhRunner: Send + Sync {
    fn run<'a>(
        &'a self,
        argv: &'a [String],
        stdin: Vec<u8>,
        token: &'a SecretString,
        timeout: Duration,
    ) -> BoxFuture<'a, Result<GhOutput, GhRunError>>;
}

pub(crate) struct ProcessGhRunner {
    binary: PathBuf,
}

impl ProcessGhRunner {
    pub(crate) fn new(configured: Option<&Path>) -> Self {
        let binary = configured.map_or_else(default_gh_binary, Path::to_owned);
        Self { binary }
    }
}

fn default_gh_binary() -> PathBuf {
    let path = std::env::var_os("PATH").unwrap_or_default();
    ["/opt/homebrew/bin/gh", "/usr/local/bin/gh", "/usr/bin/gh"]
        .into_iter()
        .map(PathBuf::from)
        .chain(
            std::env::split_paths(&path)
                .filter(|dir| dir.is_absolute())
                .map(|dir| dir.join("gh")),
        )
        .find(|file| {
            file.metadata()
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
        .unwrap_or_else(|| PathBuf::from("gh"))
}

impl GhRunner for ProcessGhRunner {
    fn run<'a>(
        &'a self,
        argv: &'a [String],
        stdin: Vec<u8>,
        token: &'a SecretString,
        timeout: Duration,
    ) -> BoxFuture<'a, Result<GhOutput, GhRunError>> {
        Box::pin(async move {
            let home = tempfile::Builder::new()
                .permissions(Permissions::from_mode(0o700))
                .tempdir()?;
            let mut command = Command::new(&self.binary);
            command
                .args(argv)
                .env_clear()
                .envs([
                    ("PATH", DEFAULT_LAUNCHD_PATH),
                    ("GH_HOST", "github.com"),
                    ("GH_PROMPT_DISABLED", "1"),
                    ("GH_NO_UPDATE_NOTIFIER", "1"),
                    ("NO_COLOR", "1"),
                    ("GIT_CONFIG_NOSYSTEM", "1"),
                    ("GIT_CONFIG_GLOBAL", "/dev/null"),
                    ("GIT_TERMINAL_PROMPT", "0"),
                    ("GH_TOKEN", token.expose_secret()),
                ])
                .env("HOME", home.path())
                .env("GH_CONFIG_DIR", home.path().join("gh"))
                .current_dir("/");
            let outcome = run_isolated_subprocess(
                command,
                IsolatedSubprocessOptions {
                    stdin_bytes: Some(stdin),
                    max_stdout_bytes: MAX_GH_OUTPUT_BYTES,
                    max_stderr_bytes: MAX_GH_OUTPUT_BYTES,
                    timeout,
                    cancel_grace: Duration::ZERO,
                    drain_policy: OutputDrainPolicy::UntilDeadline,
                },
                None,
            )
            .await?;
            match outcome {
                SubprocessOutcome::Exited {
                    status,
                    stdout,
                    stderr,
                    stdout_truncated: false,
                    stderr_truncated: false,
                } => Ok(GhOutput {
                    exit_code: status
                        .code()
                        .unwrap_or_else(|| 128 + status.signal().unwrap_or(1)),
                    stdout,
                    stderr,
                }),
                SubprocessOutcome::Exited { .. } => Err(GhRunError::OutputTooLarge),
                SubprocessOutcome::TimedOut { .. } => Err(GhRunError::TimedOut),
                SubprocessOutcome::Cancelled(reason) => Err(io::Error::other(reason).into()),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use foreman_test_support::{FifoRendezvous, HANG_GUARD};

    use super::*;

    fn shell_runner() -> ProcessGhRunner {
        ProcessGhRunner::new(Some(Path::new("/bin/sh")))
    }

    fn shell_args(script: &str, args: [&str; 2]) -> Vec<String> {
        ["-euc", script, "gh"]
            .into_iter()
            .chain(args)
            .map(str::to_owned)
            .collect()
    }

    fn describe(result: &Result<GhOutput, GhRunError>) -> String {
        match result {
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr);
                let stderr: String = stderr.chars().take(1_000).collect();
                format!("exit code {}, stderr {stderr:?}", out.exit_code)
            }
            Err(error) => format!("{error:?}"),
        }
    }

    #[tokio::test]
    async fn process_runner_rejects_output_over_the_limit_on_either_stream() {
        let script = r#"
if [ "$1" = stderr ]; then exec 1>&2; fi
exec dd if=/dev/zero bs=65536 count="$2"
"#;
        let blocks = (MAX_GH_OUTPUT_BYTES / 65536 + 1).to_string();
        let token = SecretString::from("fixture-installation-token".to_owned());
        for stream in ["stdout", "stderr"] {
            let args = shell_args(script, [stream, &blocks]);
            let result = shell_runner()
                .run(&args, Vec::new(), &token, HANG_GUARD)
                .await;
            assert!(
                matches!(result, Err(GhRunError::OutputTooLarge)),
                "{stream}: {}",
                describe(&result)
            );
        }
    }

    #[tokio::test]
    async fn process_runner_times_out_a_child_waiting_on_a_pipe() {
        let dir = tempfile::tempdir().unwrap();
        let ready = FifoRendezvous::open(dir.path().join("ready")).unwrap();
        let hold = FifoRendezvous::open(dir.path().join("hold")).unwrap();
        let args = shell_args(
            r#"
printf 'ready\n' > "$1"
exec cat "$2"
"#,
            [&ready, &hold].map(|pipe| pipe.path().to_str().unwrap()),
        );
        let token = SecretString::from("fixture-installation-token".to_owned());
        let runner = shell_runner();
        let timeout = HANG_GUARD * 2;
        let result = runner.run(&args, Vec::new(), &token, timeout);
        tokio::pin!(result);
        tokio::select! {
            ready = ready.read_line_async(HANG_GUARD) => assert_eq!(ready.unwrap(), "ready"),
            early = &mut result => {
                fs::write(ready.path(), "\n").unwrap();
                panic!("configured gh exited before reaching the pipe: {}", describe(&early));
            }
        }
        tokio::time::pause();
        tokio::time::advance(timeout).await;
        let result = result.await;
        assert!(
            matches!(result, Err(GhRunError::TimedOut)),
            "{}",
            describe(&result)
        );
    }
}
