use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use foreman_ipc::cli::CliError;
use foreman_protocol::{EXIT_FINDINGS, EXIT_OK, SIDECAR_DIRS, SidecarDirs};
use serde_json::Value;

use super::ops::{CmdOutput, first_non_empty};
use super::paths::is_safe_env_base_dir;
use super::{Platform, UpgradeEnv, UpgradeOps, UpgradeRun, UpgradeStep, progress};
use crate::{RpcOptions, posix::quote_posix_arg};

const LAUNCHD_BOOTSTRAP_ATTEMPTS: usize = 4;
const LAUNCHD_BOOTSTRAP_RETRY_DELAY: Duration = Duration::from_millis(125);
const LAUNCHD_UNLOAD_POLLS: u32 = 60;
const LAUNCHD_ROLLBACK_UNLOAD_POLLS: u32 = 4;
const LAUNCHD_UNLOAD_POLL_INTERVAL: Duration = Duration::from_millis(500);
const FOREMAND_LAUNCHD_LABEL: &str = "com.vulcancodehq.foreman.foremand";
const BROKERD_LAUNCHD_LABEL: &str = "com.vulcancodehq.foreman.brokerd";
pub(super) const FOREMAND_STEP: &str = "service-foremand";

pub(crate) const SYSTEM_LAUNCHDAEMONS_DIR: &str = "/Library/LaunchDaemons";
pub(super) const POST_RESTART_DOCTOR_MAX_RETRIES: usize = 6;
pub(super) const POST_RESTART_DOCTOR_RETRY_DELAY: Duration = Duration::from_millis(500);
const POST_RESTART_STATUS_TIMEOUT: Duration = Duration::from_secs(5);
pub(super) const SIDECAR_SERVICES: [&str; 5] = ["brokerd", "relayd", "reviewerd", "qad", "diagd"];

#[derive(Debug, Clone)]
pub(super) struct ServiceTarget {
    pub(super) step_name: String,
    pub(super) label: String,
    pub(super) manifest_path: PathBuf,
    pub(super) installed: bool,
    pub(super) use_sudo: bool,
    pub(super) program: &'static str,
    pub(super) args: Vec<String>,
}

impl ServiceTarget {
    pub(super) fn system_launchd(step_name: String, label: String, manifest_path: PathBuf) -> Self {
        Self {
            step_name,
            args: vec![
                "kickstart".to_owned(),
                "-k".to_owned(),
                format!("system/{label}"),
            ],
            label,
            manifest_path,
            installed: true,
            use_sudo: true,
            program: "launchctl",
        }
    }

    pub(super) fn sidecar(&self) -> Option<SidecarDirs> {
        let name = self.step_name.strip_prefix("service-")?;
        SIDECAR_DIRS.into_iter().find(|dirs| dirs.log_dir == name)
    }

    pub(super) fn launchd_target(&self) -> Result<&str, String> {
        self.args
            .last()
            .map(String::as_str)
            .ok_or_else(|| format!("missing launchctl target for {}", self.label))
    }

    fn launchd_domain(&self) -> Result<&str, String> {
        self.launchd_target()?
            .rsplit_once('/')
            .map(|(domain, _)| domain)
            .ok_or_else(|| "missing launchd domain".to_owned())
    }

    fn invoke(&self, run: &UpgradeRun<'_>, args: &[&OsStr]) -> Result<(), String> {
        run.ops
            .run_service_command(self.use_sudo, self.program, args, run.rpc.json)
    }

    fn bootout(&self, run: &UpgradeRun<'_>) -> Result<(), String> {
        self.invoke(
            run,
            &[OsStr::new("bootout"), OsStr::new(self.launchd_target()?)],
        )
    }

    fn bootstrap(&self, run: &UpgradeRun<'_>) -> Result<(), String> {
        let args = [
            OsStr::new("bootstrap"),
            OsStr::new(self.launchd_domain()?),
            self.manifest_path.as_os_str(),
        ];
        for _ in 1..LAUNCHD_BOOTSTRAP_ATTEMPTS {
            if self.invoke(run, &args).is_ok() {
                return Ok(());
            }
            run.ops.sleep(LAUNCHD_BOOTSTRAP_RETRY_DELAY);
        }
        self.invoke(run, &args)
    }

    fn start_or_restart(&self, run: &UpgradeRun<'_>, loaded: bool, reload: bool) -> UpgradeStep {
        let sudo = if self.use_sudo { " (sudo)" } else { "" };
        let (action, done) = if loaded {
            ("Restarting", "restarted")
        } else {
            ("Starting", "started")
        };
        progress(run.rpc.json, &format!("{action} {}{sudo}...", self.label));
        let result = if loaded {
            restart_one(run, self, reload)
        } else if self.program == "launchctl" {
            self.bootstrap(run)
        } else {
            self.invoke(
                run,
                &[
                    OsStr::new("--user"),
                    OsStr::new("start"),
                    OsStr::new(&self.label),
                ],
            )
        };
        match result {
            Ok(()) => UpgradeStep::new(&self.step_name, "ok", format!("{done} {}", self.label)),
            Err(err) => UpgradeStep::new(&self.step_name, "failed", err),
        }
    }

    pub(super) fn unload_launchd(&self, run: &UpgradeRun<'_>) -> Result<(), String> {
        let bootout_error = self.bootout(run).err();
        self.wait_for_unload(run, LAUNCHD_UNLOAD_POLLS)
            .map_err(|error| match bootout_error {
                Some(bootout) => format!("{bootout}. {error}"),
                None => error,
            })
    }

    pub(super) fn reload_launchd(&self, run: &UpgradeRun<'_>) -> Result<(), String> {
        self.unload_launchd(run)?;
        self.bootstrap(run)
    }

    fn preview_launchd_reload(&self) -> Result<String, String> {
        let sudo = if self.use_sudo { "sudo " } else { "" };
        let target = self.launchd_target()?;
        let domain = self.launchd_domain()?;
        let plist = quote_posix_arg(&self.manifest_path.to_string_lossy());
        let bootstrap = format!("{sudo}launchctl bootstrap {domain} {plist}");
        let reload = format!(
            "if loaded, {sudo}launchctl bootout {target}, wait for unload, then {bootstrap}"
        );
        if self.use_sudo {
            Ok(reload)
        } else {
            Ok(format!(
                "{reload}. If unloaded and unreachable, {bootstrap}"
            ))
        }
    }

    pub(super) fn bootstrap_restored_sidecar(&self, run: &UpgradeRun<'_>) -> Result<(), String> {
        self.wait_for_unload(run, LAUNCHD_ROLLBACK_UNLOAD_POLLS)?;
        self.bootstrap(run)
    }

    fn wait_for_unload(&self, run: &UpgradeRun<'_>, polls: u32) -> Result<(), String> {
        for poll in 0..=polls {
            if poll > 0 {
                run.ops.sleep(LAUNCHD_UNLOAD_POLL_INTERVAL);
            }
            if !run.ops.is_service_loaded(self)? {
                return Ok(());
            }
        }
        Err(format!(
            "launchd did not unload {} within {} seconds",
            self.label,
            (LAUNCHD_UNLOAD_POLL_INTERVAL * polls).as_secs(),
        ))
    }
}

#[derive(Default)]
pub(super) struct ManifestChanges {
    pub(super) foremand: bool,
    pub(super) current_sidecars: BTreeSet<String>,
    pub(super) blocked_sidecars: BTreeMap<String, String>,
    pub(super) sidecars: BTreeMap<String, SidecarRefresh>,
}

impl ManifestChanges {
    pub(super) fn kept_previous_broker(&self) -> bool {
        self.blocked_sidecars.contains_key(BROKERD_LAUNCHD_LABEL)
            || matches!(
                self.sidecars.get(BROKERD_LAUNCHD_LABEL),
                Some(SidecarRefresh::Failed)
            )
    }
}

pub(super) enum SidecarRefresh {
    Reloaded,
    Inactive,
    Failed,
}

impl SidecarRefresh {
    fn service_step(&self, service: &ServiceTarget) -> UpgradeStep {
        let (status, detail) = match self {
            Self::Reloaded => ("ok", format!("reloaded {}", service.label)),
            Self::Inactive => ("skipped", format!("not loaded/active: {}", service.label)),
            Self::Failed => (
                "skipped",
                format!("plist refresh failed for {}", service.label),
            ),
        };
        UpgradeStep::new(&service.step_name, status, detail)
    }
}

pub(crate) fn foremand_launchagent(home: Option<&Path>) -> Option<PathBuf> {
    let home = home.filter(|h| is_safe_env_base_dir(h))?;
    Some(
        home.join("Library")
            .join("LaunchAgents")
            .join(format!("{FOREMAND_LAUNCHD_LABEL}.plist")),
    )
}

pub(crate) fn sidecar_launchd_manifests(
    dir: &Path,
) -> impl Iterator<Item = (&'static str, String, PathBuf)> + '_ {
    SIDECAR_SERVICES.into_iter().map(move |name| {
        let label = format!("com.vulcancodehq.foreman.{name}");
        let path = dir.join(format!("{label}.plist"));
        (name, label, path)
    })
}

pub(super) fn user_service_manifest_path(
    platform: Platform,
    home: Option<&Path>,
) -> Option<PathBuf> {
    match platform {
        Platform::MacOs => foremand_launchagent(home),
        Platform::Linux => home.filter(|h| is_safe_env_base_dir(h)).map(|home| {
            home.join(".config")
                .join("systemd")
                .join("user")
                .join("foremand.service")
        }),
    }
}

pub(super) fn discover_services(env: &UpgradeEnv) -> Vec<ServiceTarget> {
    let mut services = Vec::with_capacity(6);
    match env.platform {
        Platform::MacOs => {
            for (name, label, manifest_path) in sidecar_launchd_manifests(&env.system_launchd_dir) {
                let installed = manifest_path.is_file();
                let step_name = format!("service-{name}");
                services.push(ServiceTarget {
                    installed,
                    ..ServiceTarget::system_launchd(step_name, label, manifest_path)
                });
            }
            if let Some(manifest_path) =
                user_service_manifest_path(Platform::MacOs, env.home.as_deref())
            {
                let label = FOREMAND_LAUNCHD_LABEL.to_owned();
                let installed = manifest_path.is_file();
                services.push(ServiceTarget {
                    step_name: FOREMAND_STEP.to_owned(),
                    label: label.clone(),
                    manifest_path,
                    installed,
                    use_sudo: false,
                    program: "launchctl",
                    args: vec![
                        "kickstart".to_owned(),
                        "-k".to_owned(),
                        format!("gui/{}/{label}", env.uid),
                    ],
                });
            }
        }
        Platform::Linux => {
            for name in SIDECAR_SERVICES {
                let unit = format!("foreman-{name}.service");
                let manifest_path = env.system_systemd_dir.join(&unit);
                let installed = manifest_path.is_file();
                services.push(ServiceTarget {
                    step_name: format!("service-{name}"),
                    label: unit.clone(),
                    manifest_path,
                    installed,
                    use_sudo: true,
                    program: "systemctl",
                    args: vec!["restart".to_owned(), unit],
                });
            }
            if let Some(manifest_path) =
                user_service_manifest_path(Platform::Linux, env.home.as_deref())
            {
                let installed = manifest_path.is_file();
                services.push(ServiceTarget {
                    step_name: FOREMAND_STEP.to_owned(),
                    label: "foremand.service".to_owned(),
                    manifest_path,
                    installed,
                    use_sudo: false,
                    program: "systemctl",
                    args: vec![
                        "--user".to_owned(),
                        "restart".to_owned(),
                        "foremand.service".to_owned(),
                    ],
                });
            }
        }
    }
    services
}

fn summarize_doctor_json(stdout: &str) -> Option<String> {
    let val: Value = serde_json::from_str(stdout).ok()?;
    let summary = val.get("summary")?;
    let pass = summary.get("pass").and_then(Value::as_u64)?;
    let warn = summary.get("warn").and_then(Value::as_u64)?;
    let fail = summary.get("fail").and_then(Value::as_u64)?;
    let skip = summary.get("skip").and_then(Value::as_u64)?;
    Some(format!("pass={pass} warn={warn} fail={fail} skip={skip}"))
}

fn doctor_check_service_step(category: &str, name: &str) -> Option<&'static str> {
    match (category, name) {
        ("control_plane", "foremand_socket" | "foremand_lane_socket") => Some(FOREMAND_STEP),
        ("sidecars", "sidecar_broker") => Some("service-brokerd"),
        ("sidecars", "sidecar_relay") => Some("service-relayd"),
        ("sidecars", "sidecar_reviewer") => Some("service-reviewerd"),
        ("sidecars", "sidecar_qa_lane" | "sidecar_qa_founder") => Some("service-qad"),
        ("sidecars", "sidecar_diag") => Some("service-diagd"),
        _ => None,
    }
}

fn doctor_has_transient_daemon_failure(
    stdout: &str,
    restarted_services: &BTreeSet<String>,
) -> bool {
    let Ok(val) = serde_json::from_str::<Value>(stdout) else {
        return false;
    };
    let Some(checks) = val.get("checks").and_then(Value::as_array) else {
        return false;
    };
    checks.iter().any(|check| {
        if check.get("status").and_then(Value::as_str) != Some("fail") {
            return false;
        }
        let (Some(category), Some(name)) = (
            check.get("category").and_then(Value::as_str),
            check.get("name").and_then(Value::as_str),
        ) else {
            return false;
        };
        doctor_check_service_step(category, name)
            .is_some_and(|step| restarted_services.contains(step))
    })
}

pub(super) fn preview(run: &UpgradeRun<'_>, reinstall: bool, steps: &mut Vec<UpgradeStep>) {
    if run.args.skip_services {
        steps.push(UpgradeStep::new(
            "services",
            "skipped",
            "--skip-services set",
        ));
        return;
    }
    for svc in &run.services {
        let step = if !svc.installed {
            UpgradeStep::new(
                &svc.step_name,
                "skipped",
                format!("not installed: {}", svc.manifest_path.display()),
            )
        } else if reinstall && svc.program == "launchctl" {
            match svc.preview_launchd_reload() {
                Ok(detail) => UpgradeStep::new(&svc.step_name, "planned", detail),
                Err(error) => UpgradeStep::new(&svc.step_name, "failed", error),
            }
        } else {
            let detail = match (svc.use_sudo, reinstall) {
                (true, true) => format!(
                    "sudo {} {} (if loaded/active)",
                    svc.program,
                    svc.args.join(" ")
                ),
                (true, false) => format!("check whether {} is loaded/active", svc.label),
                (false, true) => format!(
                    "start {} if unloaded and unreachable, or restart it if loaded",
                    svc.label
                ),
                (false, false) => format!(
                    "start {} if unloaded and unreachable, or restart a loaded service if it is unreachable, it does not report the installed version or a launchd manifest changes",
                    svc.label
                ),
            };
            UpgradeStep::new(&svc.step_name, "planned", detail)
        };
        steps.push(step);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ServiceMode {
    Upgrade,
    Converge,
}

pub(super) fn restart(
    run: &UpgradeRun<'_>,
    changed: &ManifestChanges,
    mode: ServiceMode,
    foremand_running: bool,
    steps: &mut Vec<UpgradeStep>,
) -> Result<BTreeSet<String>, CliError> {
    let mut restarted = BTreeSet::new();
    if run.args.skip_services {
        steps.push(UpgradeStep::new(
            "services",
            "skipped",
            "--skip-services set",
        ));
        return Ok(restarted);
    }
    for svc in &run.services {
        if let Some(refresh) = changed.sidecars.get(&svc.label) {
            if matches!(refresh, SidecarRefresh::Reloaded) {
                restarted.insert(svc.step_name.clone());
            }
            steps.push(refresh.service_step(svc));
            continue;
        }
        if !svc.installed {
            steps.push(UpgradeStep::new(
                &svc.step_name,
                "skipped",
                format!("not installed: {}", svc.manifest_path.display()),
            ));
            continue;
        }
        if let Some(reason) = changed.blocked_sidecars.get(&svc.label) {
            steps.push(UpgradeStep::new(
                &svc.step_name,
                "failed",
                format!("left {} as it is because {reason}", svc.label),
            ));
            continue;
        }
        let loaded = run.ops.is_service_loaded(svc).map_err(CliError::runtime)?;
        if !loaded && svc.use_sudo {
            steps.push(UpgradeStep::new(
                &svc.step_name,
                "skipped",
                format!("not loaded/active: {}", svc.label),
            ));
            continue;
        }
        if (!loaded && foremand_running)
            || (mode == ServiceMode::Converge
                && (svc.use_sudo || (foremand_running && !changed.foremand)))
        {
            steps.push(UpgradeStep::new(
                &svc.step_name,
                "ok",
                format!("already running: {}", svc.label),
            ));
            continue;
        }
        let reload = mode == ServiceMode::Upgrade || (changed.foremand && !svc.use_sudo);
        let step = svc.start_or_restart(run, loaded, reload);
        if step.status == "ok" {
            restarted.insert(svc.step_name.clone());
        }
        steps.push(step);
    }
    Ok(restarted)
}

fn restart_one(run: &UpgradeRun<'_>, svc: &ServiceTarget, reload: bool) -> Result<(), String> {
    if reload && svc.program == "launchctl" {
        svc.reload_launchd(run)
    } else {
        let args: Vec<_> = svc.args.iter().map(OsStr::new).collect();
        svc.invoke(run, &args)
    }
}

pub(super) fn query_restarted_foremand(run: &UpgradeRun<'_>) -> Result<Option<Value>, String> {
    let rpc = RpcOptions {
        explicit_timeout: Some(
            run.rpc
                .explicit_timeout
                .unwrap_or(POST_RESTART_STATUS_TIMEOUT),
        ),
        ..run.rpc
    };
    for _ in 0..POST_RESTART_DOCTOR_MAX_RETRIES {
        if let Ok(Some(status)) = run.ops.query_status(&rpc) {
            return Ok(Some(status));
        }
        run.ops.sleep(POST_RESTART_DOCTOR_RETRY_DELAY);
    }
    run.ops.query_status(&rpc)
}

pub(super) fn run_post_upgrade_doctor(
    run: &UpgradeRun<'_>,
    restarted: &BTreeSet<String>,
    steps: &mut Vec<UpgradeStep>,
) {
    if run.args.skip_doctor {
        steps.push(UpgradeStep::new("doctor", "skipped", "--skip-doctor set"));
        return;
    }
    progress(run.rpc.json, "Running post-upgrade foreman doctor...");
    let foreman = run.prefix.join("bin/foreman");
    let (status, detail) = match doctor_with_retries(run.ops, run.rpc, &foreman, restarted) {
        Ok(out) if out.exit_code == EXIT_OK => (
            "ok",
            summarize_doctor_json(&out.stdout)
                .unwrap_or_else(|| "all doctor checks passed".to_owned()),
        ),
        Ok(out) if out.exit_code == EXIT_FINDINGS => (
            "findings",
            summarize_doctor_json(&out.stdout)
                .unwrap_or_else(|| first_non_empty(&out.stderr, &out.stdout).to_owned()),
        ),
        Ok(out) => (
            "failed",
            format!(
                "foreman doctor exited {}: {}",
                out.exit_code,
                first_non_empty(&out.stderr, &out.stdout)
            ),
        ),
        Err(err) => ("failed", err),
    };
    steps.push(UpgradeStep::new("doctor", status, detail));
}

fn doctor_with_retries(
    ops: &dyn UpgradeOps,
    rpc: RpcOptions<'_>,
    binary: &Path,
    restarted: &BTreeSet<String>,
) -> Result<CmdOutput, String> {
    let timeout = rpc
        .explicit_timeout
        .and_then(|duration| u64::try_from(duration.as_millis()).ok());
    for _ in 0..POST_RESTART_DOCTOR_MAX_RETRIES {
        let out = ops.run_doctor(binary, rpc.socket, timeout)?;
        if out.exit_code != EXIT_FINDINGS
            || restarted.is_empty()
            || !doctor_has_transient_daemon_failure(&out.stdout, restarted)
        {
            return Ok(out);
        }
        ops.sleep(POST_RESTART_DOCTOR_RETRY_DELAY);
    }
    ops.run_doctor(binary, rpc.socket, timeout)
}
