use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use foreman_git::RepoSlug;
use foreman_protocol::RpcError;
use foreman_protocol::diag::{PrCheckConclusion, PrCheckVerification};
use foreman_runtime::subprocess::{
    IsolatedSubprocessOptions, OutputDrainPolicy, SubprocessOutcome,
};
use foreman_runtime::{
    SessionDescriptor, SessionProcess, SessionRequest, SessionRole, SessionTransport,
};
use nix::sys::stat::{Mode, umask};
use tokio::process::Command;
use tokio::time::Instant;
use uuid::Uuid;

use super::jobs::Cancellation;
use super::watch_events::DiagnosticChange;
use super::{DiagService, check_cancelled, err};
use crate::recipe::{build_scrubbed_command_env, validate_command_argv};
use crate::rpc::{
    ConfiguredPrCheck, ERR_CANCELLED, ERR_INTERNAL, ERR_INVALID_PARAMS, ERR_RECIPE_INVALID,
    ERR_WORKSPACE_ERROR, PrCheckParams, PrCheckResponse, PrCheckSetup,
};

const MAX_STREAM: usize = 256 * 1024;
const MAX_SUMMARY: usize = 32 * 1024;
const MAX_REASON: usize = 512;
const POST_RUN_AUDIT_BUDGET: Duration = Duration::from_secs(10);

impl DiagService {
    pub(super) async fn run_pr_check(
        &self,
        jid: &str,
        slug: &RepoSlug,
        p: &PrCheckParams,
        mut cancel: Cancellation,
    ) -> Result<PrCheckResponse, RpcError> {
        if let Some(policy) = &p.configured {
            return Ok(self
                .configured_check(jid, slug, (p, policy), &mut cancel)
                .await);
        }
        check_cancelled(&cancel)?;
        let (argv, extra) = self.command(slug, p).await?;
        validate_command_argv("diag.pr_check", &argv).map_err(|e| err(ERR_RECIPE_INVALID, e))?;
        let ws = self
            .workspaces
            .provision_isolated_workspace(slug, &p.commit_sha, jid)
            .await
            .map_err(|e| err(ERR_WORKSPACE_ERROR, e))?;
        check_cancelled(&cancel)?;
        let tmp = TempDirGuard::prepare(&self.config.diag_home, jid).await?;
        let run = self.check_run((jid, p), ws.path(), &tmp, &extra)?;
        let timeout =
            Duration::from_secs(p.timeout_secs.unwrap_or(self.config.default_timeout_secs));
        let step = run
            .execute(run.command(&argv), timeout, &mut cancel, |pid| {
                run.started(pid)
            })
            .await?;
        Ok(PrCheckResponse {
            job_id: jid.into(),
            exit_code: step.exit_code,
            timed_out: step.timed_out,
            stdout_summary: step.summary(),
            dep_manifest_hash: ws.dep_manifest_hash().map(str::to_owned),
            seed_reused: ws.seed_reused(),
            verification: None,
        })
    }

    async fn configured_check(
        &self,
        jid: &str,
        slug: &RepoSlug,
        (p, policy): (&PrCheckParams, &ConfiguredPrCheck),
        cancel: &mut Cancellation,
    ) -> PrCheckResponse {
        let mut outcome = ConfiguredOutcome::default();
        let result = async {
            check_cancelled(cancel)?;
            let ws = self.workspaces.provision_configured_workspace(slug, &p.commit_sha, jid).await
                .map_err(|error| err(ERR_WORKSPACE_ERROR, error))?;
            let executed = async {
                let tmp = TempDirGuard::prepare(&self.config.diag_home, jid).await?;
                let run = self.check_run((jid, p), ws.path(), &tmp, &BTreeMap::new())?;
                let mirror = self.workspaces.mirrors().mirror_path(slug);
                run.configured(policy, (&mirror, &tmp.0), cancel, &mut outcome).await
            }.await;
            match ws.reclaim() {
                Ok(()) => outcome.verification.cleanup_ok = true,
                Err(error) => {
                    tracing::warn!(job_id = jid, %error, "could not reclaim configured PR check workspace");
                    outcome.verification.reasons.push("workspace cleanup failed".into());
                }
            }
            executed?;
            check_cancelled(cancel)?;
            if !outcome.verification.cleanup_ok {
                return Err(err(ERR_WORKSPACE_ERROR, "workspace cleanup failed"));
            }
            Ok(())
        }.await;
        outcome.response(jid, result, self.clock.as_ref())
    }

    fn check_run<'a>(
        &'a self,
        (jid, params): (&'a str, &'a PrCheckParams),
        workspace: &'a Path,
        tmp: &TempDirGuard,
        extra: &BTreeMap<String, String>,
    ) -> Result<CheckRun<'a>, RpcError> {
        let env = build_scrubbed_command_env(&self.base_env, &self.config.diag_home, &tmp.0, extra)
            .map_err(|error| err(ERR_RECIPE_INVALID, error))?;
        Ok(CheckRun {
            service: self,
            params,
            job_id: jid,
            workspace,
            env,
        })
    }

    async fn command(
        &self,
        slug: &RepoSlug,
        p: &PrCheckParams,
    ) -> Result<(Vec<String>, BTreeMap<String, String>), RpcError> {
        match (p.recipe_path.as_deref(), p.check_id.as_deref()) {
            (Some(rp), Some(cid)) => {
                let rec = self
                    .load_recipe(slug, &p.commit_sha, p.recipe_revision.as_deref(), rp)
                    .await?;
                let e = rec
                    .find_check(cid)
                    .ok_or_else(|| err(ERR_RECIPE_INVALID, format!("check `{cid}` missing")))?;
                Ok((e.drive.argv.clone(), e.env.clone()))
            }
            _ => {
                let argv = p
                    .command
                    .clone()
                    .ok_or_else(|| err(ERR_INVALID_PARAMS, "missing command"))?;
                Ok((argv, p.env.clone()))
            }
        }
    }
}

#[derive(Default)]
struct ConfiguredOutcome {
    exit_code: i32,
    timed_out: bool,
    stdout_summary: String,
    verification: PrCheckVerification,
}

impl ConfiguredOutcome {
    fn response(
        mut self,
        job_id: &str,
        result: Result<(), RpcError>,
        clock: &dyn crate::peer::Clock,
    ) -> PrCheckResponse {
        let facts = &mut self.verification;
        facts.finished_at = Some(
            clock
                .now_utc()
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        );
        match result {
            Ok(()) => {
                facts.verified = true;
                facts.conclusion = Some(PrCheckConclusion::for_validation(
                    self.exit_code,
                    self.timed_out,
                    facts.clean_after == Some(true),
                ));
            }
            Err(mut error) => {
                if self.exit_code == 0 {
                    self.exit_code = -1;
                }
                error
                    .message
                    .truncate(error.message.floor_char_boundary(MAX_REASON));
                if !facts.reasons.contains(&error.message) {
                    facts.reasons.push(error.message);
                }
                facts.error_code = Some(error.code);
            }
        }
        PrCheckResponse {
            job_id: job_id.into(),
            exit_code: self.exit_code,
            timed_out: self.timed_out,
            stdout_summary: self.stdout_summary,
            dep_manifest_hash: None,
            seed_reused: false,
            verification: Some(self.verification),
        }
    }
}

struct StepOutput {
    exit_code: i32,
    timed_out: bool,
    signal: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl StepOutput {
    fn summary(&self) -> String {
        format_summary(&self.stdout, &self.stderr)
    }
}

struct CheckRun<'a> {
    service: &'a DiagService,
    params: &'a PrCheckParams,
    job_id: &'a str,
    workspace: &'a Path,
    env: BTreeMap<String, String>,
}

impl CheckRun<'_> {
    fn command(&self, argv: &[String]) -> Command {
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..])
            .current_dir(self.workspace)
            .env_clear()
            .envs(&self.env);
        // SAFETY: umask(2) is async-signal-safe and the hook allocates nothing and takes no locks.
        unsafe {
            cmd.pre_exec(|| {
                umask(Mode::S_IWGRP | Mode::S_IWOTH);
                Ok(())
            });
        }
        cmd
    }

    fn started(&self, pid: u32) {
        self.service.watch_events.record(
            self.params,
            DiagnosticChange::Started { pid },
            self.service.clock.now_unix(),
        );
    }

    async fn execute(
        &self,
        cmd: Command,
        timeout: Duration,
        cancel: &mut Cancellation,
        on_spawn: impl FnOnce(u32) + Send,
    ) -> Result<StepOutput, RpcError> {
        check_cancelled(cancel)?;
        if timeout.is_zero() {
            return Ok(StepOutput {
                exit_code: -1,
                timed_out: true,
                signal: None,
                stdout: Vec::new(),
                stderr: Vec::new(),
            });
        }
        let descriptor = SessionDescriptor {
            role: SessionRole::Diagnostic,
            repo: self.params.repo.clone(),
            target_id: self.job_id.to_owned(),
            harness: None,
            model: None,
            session_id: Uuid::new_v4().to_string(),
            attachable: false,
        };
        let grace = Duration::from_secs(self.service.config.cleanup_grace_secs);
        run_single_pass(
            (self.service.session_transport.as_ref(), descriptor),
            cmd,
            (timeout, grace),
            cancel,
            on_spawn,
        )
        .await
    }

    async fn configured(
        &self,
        policy: &ConfiguredPrCheck,
        (mirror, temp): (&Path, &Path),
        cancel: &mut Cancellation,
        outcome: &mut ConfiguredOutcome,
    ) -> Result<(), RpcError> {
        let deadline = Instant::now() + Duration::from_secs(policy.budget_minutes * 60);
        outcome.verification.clean_before =
            Some(self.is_clean(mirror, temp, deadline, cancel).await?);
        if outcome.verification.clean_before != Some(true) {
            return Err(err(
                ERR_WORKSPACE_ERROR,
                "diagnostic checkout was dirty before setup",
            ));
        }
        let setup = if policy.setup == PrCheckSetup::Auto {
            let workspace = self.workspace.to_path_buf();
            tokio::task::spawn_blocking(move || frozen_setup(&workspace))
                .await
                .map_err(|error| err(ERR_INTERNAL, error))??
        } else {
            None
        };
        for (index, argv) in setup.iter().chain(&policy.commands).enumerate() {
            let step = self
                .execute(
                    self.command(argv),
                    deadline.saturating_duration_since(Instant::now()),
                    cancel,
                    |pid| {
                        if index == 0 {
                            self.started(pid);
                        }
                    },
                )
                .await?;
            append_summary(&mut outcome.stdout_summary, &step.summary());
            outcome.exit_code = step.exit_code;
            outcome.timed_out = step.timed_out;
            if step.exit_code != 0 || step.timed_out {
                if index == 0 && setup.is_some() {
                    let reason = if step.timed_out {
                        "diagnostic setup timed out"
                    } else {
                        "diagnostic setup failed"
                    };
                    return Err(err(ERR_WORKSPACE_ERROR, reason));
                }
                outcome.verification.signal = step.signal;
                break;
            }
        }
        let audit_deadline = deadline.max(Instant::now() + POST_RUN_AUDIT_BUDGET);
        let clean_after = self.is_clean(mirror, temp, audit_deadline, cancel).await?;
        outcome.verification.clean_after = Some(clean_after);
        let reasons = &mut outcome.verification.reasons;
        if outcome.timed_out {
            reasons.push("validation command timed out".into());
        } else if let Some(signal) = outcome.verification.signal {
            reasons.push(format!("validation command terminated by signal {signal}"));
        } else if outcome.exit_code != 0 {
            reasons.push(format!(
                "validation command exited with status {}",
                outcome.exit_code
            ));
        }
        if !clean_after {
            let reason = "diagnostic checkout changed during validation";
            append_summary(&mut outcome.stdout_summary, reason);
            reasons.push(reason.into());
        }
        Ok(())
    }

    async fn is_clean(
        &self,
        mirror: &Path,
        temp: &Path,
        deadline: Instant,
        cancel: &mut Cancellation,
    ) -> Result<bool, RpcError> {
        if !std::fs::symlink_metadata(self.workspace).is_ok_and(|meta| meta.is_dir()) {
            return Err(err(
                ERR_WORKSPACE_ERROR,
                "diagnostic checkout is unavailable",
            ));
        }
        if entry_exists(&self.workspace.join(".git"))? {
            return Ok(false);
        }
        let audit = temp.join(format!("audit-{}", Uuid::new_v4()));
        let mut init = self.audit_git();
        init.args(["init", "--quiet", "--bare", "--template="])
            .arg(&audit);
        self.audit_step(init, deadline, cancel).await?;
        std::fs::write(audit.join("HEAD"), format!("{}\n", self.params.commit_sha))
            .map_err(|error| err(ERR_WORKSPACE_ERROR, error))?;
        let audit_command = || {
            let mut git = self.audit_git();
            git.arg("--git-dir")
                .arg(&audit)
                .arg("--work-tree")
                .arg(self.workspace)
                .env("GIT_OBJECT_DIRECTORY", mirror.join("objects"));
            git
        };
        let mut index = audit_command();
        index.args(["read-tree", &self.params.commit_sha]);
        self.audit_step(index, deadline, cancel).await?;
        let mut status = audit_command();
        status.args(["status", "--porcelain=v1", "-z", "--untracked-files=normal"]);
        Ok(self.audit_step(status, deadline, cancel).await?.is_empty())
    }

    fn audit_git(&self) -> Command {
        let mut git = Command::new("git");
        git.env_clear()
            .env("LC_ALL", "C")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .args([
                "--no-optional-locks",
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.fsmonitor=false",
            ]);
        if let Some(path) = self.env.get("PATH") {
            git.env("PATH", path);
        }
        git
    }

    async fn audit_step(
        &self,
        cmd: Command,
        deadline: Instant,
        cancel: &mut Cancellation,
    ) -> Result<Vec<u8>, RpcError> {
        let step = self
            .execute(
                cmd,
                deadline.saturating_duration_since(Instant::now()),
                cancel,
                |_| {},
            )
            .await?;
        if step.timed_out {
            Err(err(
                ERR_WORKSPACE_ERROR,
                "Git status verification timed out",
            ))
        } else if step.exit_code == 0 {
            Ok(step.stdout)
        } else {
            Err(err(
                ERR_WORKSPACE_ERROR,
                "could not verify diagnostic Git status",
            ))
        }
    }
}

fn entry_exists(path: &Path) -> Result<bool, RpcError> {
    Ok(checkout_entry(path)?.is_some())
}

fn checkout_entry(path: &Path) -> Result<Option<std::fs::Metadata>, RpcError> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(err(ERR_WORKSPACE_ERROR, error)),
    }
}

fn setup_file(path: &Path) -> Result<bool, RpcError> {
    match checkout_entry(path)? {
        Some(metadata) if metadata.file_type().is_file() => Ok(true),
        Some(_) => Err(err(
            ERR_RECIPE_INVALID,
            "automatic setup requires regular manifest and lock files",
        )),
        None => Ok(false),
    }
}

pub(super) fn frozen_setup(workspace: &Path) -> Result<Option<Vec<String>>, RpcError> {
    if !setup_file(&workspace.join("package.json"))? {
        return Ok(None);
    }
    let mut locks = Vec::new();
    for lock in [
        "pnpm-lock.yaml",
        "package-lock.json",
        "npm-shrinkwrap.json",
        "yarn.lock",
        "bun.lock",
        "bun.lockb",
        "deno.lock",
        "Cargo.lock",
        "poetry.lock",
        "uv.lock",
        "Pipfile.lock",
        "Gemfile.lock",
        "composer.lock",
    ] {
        if setup_file(&workspace.join(lock))? {
            locks.push(lock);
        }
    }
    let argv: &[&str] = match locks.as_slice() {
        ["pnpm-lock.yaml"] => &["pnpm", "install", "--frozen-lockfile"],
        ["package-lock.json"] => &["npm", "ci"],
        _ => {
            return Err(err(
                ERR_RECIPE_INVALID,
                "automatic setup requires a single supported lockfile",
            ));
        }
    };
    Ok(Some(argv.iter().map(|arg| (*arg).to_owned()).collect()))
}

fn append_summary(summary: &mut String, output: &str) {
    if output.is_empty() || summary.len() == MAX_SUMMARY {
        return;
    }
    if !summary.is_empty() {
        summary.push('\n');
    }
    summary.push_str(&output[..output.floor_char_boundary(MAX_SUMMARY - summary.len())]);
}

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    async fn prepare(home: &Path, job_id: &str) -> Result<Self, RpcError> {
        let dir = home
            .join("tmp")
            .join(format!("{job_id}-{}", Uuid::new_v4()));
        tokio::task::spawn_blocking(move || {
            std::fs::create_dir_all(&dir).map_err(|error| err(ERR_WORKSPACE_ERROR, error))?;
            Ok(Self(dir))
        })
        .await
        .map_err(|error| err(ERR_INTERNAL, error))?
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let dir = self.0.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn_blocking(move || {
                let _ = std::fs::remove_dir_all(dir);
            });
        } else {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

async fn run_single_pass(
    (transport, descriptor): (&dyn SessionTransport, SessionDescriptor),
    cmd: Command,
    (timeout, grace): (Duration, Duration),
    cancel: &mut Cancellation,
    on_spawn: impl FnOnce(u32) + Send,
) -> Result<StepOutput, RpcError> {
    let opts = IsolatedSubprocessOptions {
        stdin_bytes: None,
        max_stdout_bytes: MAX_STREAM,
        max_stderr_bytes: MAX_STREAM,
        timeout,
        cancel_grace: grace,
        drain_policy: OutputDrainPolicy::Fixed {
            timeout: Duration::from_secs(2),
            collect_on_timeout: true,
        },
    };
    let (handle, process) = transport
        .start(
            descriptor,
            SessionRequest::Subprocess {
                command: cmd,
                options: opts,
                cancel: Some(cancel),
                on_spawn: Some(Box::new(on_spawn)),
            },
        )
        .await
        .map_err(|e| err(ERR_INTERNAL, format!("spawn/wait failed: {e}")))?;
    let SessionProcess::Subprocess(process) = process else {
        return Err(err(
            ERR_INTERNAL,
            "expected a diagnostic subprocess session",
        ));
    };
    tracing::info!(session = ?handle.descriptor, "executing diagnostic session");
    match process
        .await
        .map_err(|e| err(ERR_INTERNAL, format!("spawn/wait failed: {e}")))?
    {
        SubprocessOutcome::Cancelled(reason) => Err(err(ERR_CANCELLED, reason)),
        SubprocessOutcome::TimedOut { stdout, stderr } => Ok(StepOutput {
            exit_code: -1,
            timed_out: true,
            signal: None,
            stdout,
            stderr,
        }),
        SubprocessOutcome::Exited {
            status,
            stdout,
            stderr,
            ..
        } => Ok(StepOutput {
            exit_code: status.code().unwrap_or(-1),
            timed_out: false,
            signal: status.signal(),
            stdout,
            stderr,
        }),
    }
}

fn format_summary(stdout: &[u8], stderr: &[u8]) -> String {
    let (o, e) = (
        String::from_utf8_lossy(stdout),
        String::from_utf8_lossy(stderr),
    );
    let (ot, et) = (o.trim(), e.trim());
    let s = match (ot.is_empty(), et.is_empty()) {
        (false, true) => ot.to_owned(),
        (true, false) => format!("[stderr]\n{et}"),
        (false, false) => format!("{ot}\n[stderr]\n{et}"),
        (true, true) => String::new(),
    };
    if s.len() <= MAX_SUMMARY {
        s
    } else {
        s[..s.floor_char_boundary(MAX_SUMMARY)].to_owned()
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::ExitStatusExt;
    use std::sync::{Arc, Mutex};

    use foreman_ipc::PeerCredentials;
    use foreman_protocol::RpcRequest;
    use foreman_runtime::{BoxFuture, RuntimeResult, SessionExecution, SessionHandle};
    use foreman_test_support::{TestGitRepo, UID_FOUNDER, test_uid_role_map};
    use serde_json::json;

    use crate::{browser::OsPlaywrightShimDriver, config::DiagConfig};

    use super::*;

    #[tokio::test]
    async fn diagnostic_child_uses_standard_umask() {
        const ISOLATED: &str = "FOREMAN_TEST_DIAGNOSTIC_CHILD_UMASK";
        if std::env::var_os(ISOLATED).is_none() {
            let output = Command::new("/bin/sh")
                .args(["-c", r#"umask 077 && exec "$@""#, "--"])
                .arg(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "service::check::tests::diagnostic_child_uses_standard_umask",
                ])
                .env(ISOLATED, "1")
                .output()
                .await
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{stdout}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let root = tempfile::tempdir().unwrap();
        let config = DiagConfig::for_testing(
            root.path(),
            root.path().join("diag.sock"),
            test_uid_role_map(),
        );
        let browser = Arc::new(OsPlaywrightShimDriver::from_config(&config));
        let service = Arc::new(DiagService::with_system_defaults(config, browser).unwrap());
        let params = serde_json::from_value(json!({
            "repo": "acme/test",
            "commit_sha": "a".repeat(40)
        }))
        .unwrap();
        let tmp = TempDirGuard::prepare(&service.config.diag_home, "check")
            .await
            .unwrap();
        let run = service
            .check_run(("check", &params), root.path(), &tmp, &BTreeMap::new())
            .unwrap();
        let argv = ["/bin/sh", "-c", "umask"].map(str::to_owned);
        let output = run.command(&argv).output().await.unwrap();
        service.shutdown().await;
        assert!(output.status.success(), "{output:?}");
        let mask = String::from_utf8(output.stdout).unwrap();
        assert_eq!(u32::from_str_radix(mask.trim(), 8), Ok(0o022));
    }

    #[test]
    fn automatic_setup_requires_a_supported_frozen_install() {
        for (files, expected) in [
            (&["Cargo.lock"][..], Ok(None)),
            (
                &["package.json", "pnpm-lock.yaml"][..],
                Ok(Some(vec!["pnpm", "install", "--frozen-lockfile"])),
            ),
            (
                &["package.json", "package-lock.json"][..],
                Ok(Some(vec!["npm", "ci"])),
            ),
            (
                &["package.json", "pnpm-lock.yaml", "package-lock.json"][..],
                Err(ERR_RECIPE_INVALID),
            ),
            (&["package.json", "yarn.lock"][..], Err(ERR_RECIPE_INVALID)),
            (&["package.json"][..], Err(ERR_RECIPE_INVALID)),
        ] {
            let root = tempfile::tempdir().unwrap();
            for file in files {
                std::fs::write(root.path().join(file), "").unwrap();
            }
            assert_eq!(
                frozen_setup(root.path()).map_err(|error| error.code),
                expected
                    .map(|argv| argv.map(|argv| argv.into_iter().map(str::to_owned).collect()))
                    .map_err(str::to_owned),
                "{files:?}"
            );
        }
    }

    #[derive(Default)]
    struct RecordingTransport(Mutex<Option<SessionDescriptor>>);

    impl SessionTransport for RecordingTransport {
        fn start<'a>(
            &'a self,
            descriptor: SessionDescriptor,
            request: SessionRequest<'a>,
        ) -> BoxFuture<'a, RuntimeResult<SessionExecution<'a>>> {
            assert!(matches!(request, SessionRequest::Subprocess { .. }));
            *self.0.lock().unwrap() = Some(descriptor.clone());
            Box::pin(async move {
                let process = SessionProcess::Subprocess(Box::pin(async {
                    Ok(SubprocessOutcome::Exited {
                        status: std::process::ExitStatus::from_raw(0),
                        stdout: b"injected output".to_vec(),
                        stderr: Vec::new(),
                        stdout_truncated: false,
                        stderr_truncated: false,
                    })
                }));
                Ok((SessionHandle::new(descriptor), process))
            })
        }
    }

    #[tokio::test]
    async fn pr_check_uses_the_configured_session_transport() {
        let root = tempfile::tempdir().unwrap();
        let config = DiagConfig::for_testing(
            root.path(),
            root.path().join("diag.sock"),
            test_uid_role_map(),
        );
        let browser = Arc::new(OsPlaywrightShimDriver::from_config(&config));
        let transport = Arc::new(RecordingTransport::default());
        let svc = Arc::new(
            DiagService::with_system_defaults(config, browser)
                .unwrap()
                .with_session_transport(transport.clone()),
        );
        let repo = TestGitRepo::empty();
        repo.write_file("README.md", b"diagnostic fixture\n");
        let head = repo.commit_all("fixture");
        repo.push_ref("main");
        let slug = RepoSlug::parse("acme/test").unwrap();
        svc.workspaces()
            .mirrors()
            .ensure_mirror(&slug, repo.origin_url())
            .await
            .unwrap();

        let request = RpcRequest::new(
            "diag.pr_check",
            json!({
                "repo": "acme/test", "pr": 5, "commit_sha": head, "job_id": "test-check",
                "command": ["echo", "direct output"]
            }),
        );
        let response = svc
            .handle_request(
                PeerCredentials {
                    uid: UID_FOUNDER,
                    gid: 0,
                    pid: None,
                },
                request,
            )
            .await;
        assert_eq!(
            response.result().unwrap()["stdout_summary"],
            "injected output"
        );
        let session = transport.0.lock().unwrap().take().unwrap();
        assert_eq!(
            (
                session.role,
                session.repo.as_str(),
                session.target_id.as_str()
            ),
            (SessionRole::Diagnostic, "acme/test", "test-check")
        );
        svc.shutdown().await;
    }

    #[tokio::test]
    async fn pr_check_reports_the_spawned_child_pid() {
        for (program, expected_spawn) in [("/bin/sh", true), ("", false)] {
            let (_cancel, mut cancellation) = tokio::sync::watch::channel(None);
            let mut observed = None;
            let mut command = Command::new(program);
            command.args(["-c", r#"printf '%s' "$$""#]);
            let result = run_single_pass(
                (
                    &foreman_runtime::DirectPipeTransport,
                    SessionDescriptor {
                        role: SessionRole::Diagnostic,
                        repo: "acme/test".into(),
                        target_id: "check".into(),
                        harness: None,
                        model: None,
                        session_id: "session".into(),
                        attachable: false,
                    },
                ),
                command,
                (Duration::from_secs(5), Duration::ZERO),
                &mut cancellation,
                |pid| observed = Some(pid),
            )
            .await;
            assert_eq!(result.is_ok(), expected_spawn);
            assert_eq!(observed.is_some(), expected_spawn);
            if let Some(pid) = observed {
                let result = result.unwrap();
                assert_eq!(
                    (result.exit_code, result.timed_out, result.summary()),
                    (0, false, pid.to_string())
                );
            }
        }
    }
}
