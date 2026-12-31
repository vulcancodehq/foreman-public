mod command;
mod control;
mod lane_access;
mod lane_record;
#[cfg(target_os = "macos")]
mod launchd;
mod roles;
mod sidecars;
mod storage;
mod webhooks;
mod workflow;

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use foreman_host_config::pair_config::{SYSTEM_CONFIG_PATH, user_config_path};
use foreman_host_config::providers::{PROVIDERS_FILE_PATH, read_providers};
use foreman_host_config::roles::{ROLES_FILE_PATH, read_roles};
use foreman_ipc::privilege::rundir::{DirOwner, RundirRoots, SystemAccounts};
use foreman_ipc::{SyncRpcConfig, current_euid, default_foreman_state_dir};
use foreman_protocol::{EXIT_FINDINGS, EXIT_OK, MAX_CONTROL_FRAME_BYTES, RUN_DIR, SocketEndpoint};
use serde::Serialize;

use crate::lane_pair;
use crate::upgrade::SYSTEM_LAUNCHDAEMONS_DIR;

pub(crate) use command::{BoundedCmdOutput, run_command_bounded};
use control::{
    discover_boot_rundir, probe_foremand_lane_socket, probe_foremand_socket, probe_github_sync,
    probe_host_profile, probe_recent_launch_failures, probe_rundir, report_rundir_findings,
    visual_qa_disabled,
};
use lane_record::{probe_lane_record, read_lane_record};
use sidecars::probe_run_dir;
use storage::{
    probe_cow_storage, probe_lane_caches, probe_pressure_and_governor, probe_seatbelt,
    probe_spotlight,
};
use webhooks::{TAILSCALE_CMD_TIMEOUT, probe_tailscale_funnel};

/// Result severity of an individual doctor check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Pass,
    Warn,
    Fail,
    Skip,
}

impl CheckStatus {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Warn => "WARN",
            Self::Fail => "FAIL",
            Self::Skip => "SKIP",
        }
    }
}

/// Single structured diagnostic check in a [`DoctorReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DoctorCheck {
    pub name: String,
    pub category: String,
    pub status: CheckStatus,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remediation: Option<String>,
}

/// Rollup counts across all checks in a [`DoctorReport`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct DoctorSummary {
    pub pass: usize,
    pub warn: usize,
    pub fail: usize,
    pub skip: usize,
}

/// Structured output emitted by `foreman doctor --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DoctorReport {
    pub ok: bool,
    pub strict: bool,
    pub summary: DoctorSummary,
    pub checks: Vec<DoctorCheck>,
}

impl DoctorReport {
    pub fn from_checks(strict: bool, checks: Vec<DoctorCheck>) -> Self {
        let mut summary = DoctorSummary::default();
        for c in &checks {
            match c.status {
                CheckStatus::Pass => summary.pass += 1,
                CheckStatus::Warn => summary.warn += 1,
                CheckStatus::Fail => summary.fail += 1,
                CheckStatus::Skip => summary.skip += 1,
            }
        }
        let ok = summary.fail == 0 && (!strict || summary.warn == 0);
        Self {
            ok,
            strict,
            summary,
            checks,
        }
    }

    pub const fn exit_code(&self) -> i32 {
        if self.ok { EXIT_OK } else { EXIT_FINDINGS }
    }

    pub fn format_human(&self) -> String {
        let mut out = String::new();
        for c in &self.checks {
            out.push_str(&format!(
                "[{}] {}/{}: {}\n",
                c.status.label(),
                c.category,
                c.name,
                c.detail
            ));
            if let Some(ref fix) = c.remediation {
                out.push_str(&format!("       fix: {fix}\n"));
            }
        }
        out.push_str(&format!(
            "foreman doctor: {} (pass={} warn={} fail={} skip={} strict={})",
            if self.ok { "ok" } else { "findings" },
            self.summary.pass,
            self.summary.warn,
            self.summary.fail,
            self.summary.skip,
            self.strict,
        ));
        out
    }
}

#[derive(Debug, Clone)]
pub struct DoctorHostPaths {
    pub roles_file_path: PathBuf,
    pub roles_file_owner_uid: u32,
    pub providers_file_path: PathBuf,
    pub providers_file_owner_uid: u32,
    pub pair_system_config_path: PathBuf,
    pub pair_system_config_owner_uid: u32,
    pub launchd_system_dir: PathBuf,
    #[cfg(all(feature = "test-support", target_os = "macos"))]
    launchd_fixture_owner_uid: Option<u32>,
}

impl Default for DoctorHostPaths {
    fn default() -> Self {
        Self {
            roles_file_path: PathBuf::from(ROLES_FILE_PATH),
            roles_file_owner_uid: 0,
            providers_file_path: PathBuf::from(PROVIDERS_FILE_PATH),
            providers_file_owner_uid: 0,
            pair_system_config_path: PathBuf::from(SYSTEM_CONFIG_PATH),
            pair_system_config_owner_uid: 0,
            launchd_system_dir: PathBuf::from(SYSTEM_LAUNCHDAEMONS_DIR),
            #[cfg(all(feature = "test-support", target_os = "macos"))]
            launchd_fixture_owner_uid: None,
        }
    }
}

impl DoctorHostPaths {
    fn launchd_owner(&self) -> DirOwner {
        #[cfg(all(feature = "test-support", target_os = "macos"))]
        if let Some(uid) = self.launchd_fixture_owner_uid {
            let gid = foreman_ipc::current_egid();
            return DirOwner { uid, gid };
        }
        RundirRoots::system().owner
    }
}

#[cfg(feature = "test-support")]
impl DoctorHostPaths {
    pub fn from_e2e_env() -> Self {
        let mut paths = Self::default();
        if let Some(path) = std::env::var_os("FOREMAN_E2E_ROLES_FILE") {
            paths.roles_file_path = path.into();
            paths.roles_file_owner_uid = current_euid();
            paths.providers_file_path = paths.roles_file_path.with_file_name("providers.json");
            paths.providers_file_owner_uid = current_euid();
        }
        if let Some(path) = std::env::var_os("FOREMAN_E2E_PAIR_SYSTEM_CONFIG") {
            paths.pair_system_config_path = path.into();
            paths.pair_system_config_owner_uid = current_euid();
        }
        #[cfg(target_os = "macos")]
        if let Some(path) = std::env::var_os("FOREMAN_E2E_LAUNCHD_SYSTEM_DIR") {
            paths.launchd_system_dir = path.into();
            paths.launchd_fixture_owner_uid = Some(current_euid());
        }
        paths
    }
}

/// Runtime options driving [`run_doctor_checks`].
#[derive(Debug, Clone)]
pub struct DoctorOptions {
    pub strict: bool,
    pub run_dir: PathBuf,
    pub skip_tailscale: bool,
    pub skip_seatbelt: bool,
    pub socket: Option<PathBuf>,
    pub timeout: Duration,
    pub host_paths: DoctorHostPaths,
    #[cfg(all(feature = "test-support", target_os = "macos"))]
    spotlight_probe: fn(Option<&serde_json::Value>) -> DoctorCheck,
}

impl Default for DoctorOptions {
    fn default() -> Self {
        Self {
            strict: false,
            run_dir: PathBuf::from(RUN_DIR),
            skip_tailscale: false,
            skip_seatbelt: false,
            socket: None,
            timeout: Duration::from_secs(5),
            host_paths: DoctorHostPaths::default(),
            #[cfg(all(feature = "test-support", target_os = "macos"))]
            spotlight_probe: probe_spotlight,
        }
    }
}

#[cfg(feature = "test-support")]
impl DoctorOptions {
    pub(crate) fn for_e2e(host_paths: DoctorHostPaths) -> Self {
        Self {
            host_paths,
            #[cfg(target_os = "macos")]
            spotlight_probe: |_| {
                check(
                    "filesystem",
                    "spotlight_indexing",
                    CheckStatus::Skip,
                    "Spotlight status unavailable in the e2e fixture",
                    None,
                )
            },
            ..Self::default()
        }
    }
}

fn check(
    category: &str,
    name: &str,
    status: CheckStatus,
    detail: impl Into<String>,
    remediation: Option<String>,
) -> DoctorCheck {
    DoctorCheck {
        name: name.to_owned(),
        category: category.to_owned(),
        status,
        detail: detail.into(),
        remediation,
    }
}

/// Checks the providers and roles files, and returns the credential keys of the provider routes.
fn probe_host_files(
    paths: &DoctorHostPaths,
    visual_qa: bool,
) -> ([DoctorCheck; 2], Option<BTreeSet<String>>) {
    let providers = read_providers(&paths.providers_file_path, paths.providers_file_owner_uid);
    let providers_check = roles::probe_providers_file(&paths.providers_file_path, &providers);
    let providers = providers.ok();
    let roles = read_roles(&paths.roles_file_path, paths.roles_file_owner_uid);
    let roles_check = roles::probe_roles_file(
        &paths.roles_file_path,
        &roles,
        providers.as_ref(),
        visual_qa,
    );
    let routed_keys = roles::routed_credential_keys(&roles, providers.as_ref());
    ([providers_check, roles_check], routed_keys)
}

fn probe_lane_access(
    opts: &DoctorOptions,
    status: Option<&serde_json::Value>,
    routed_keys: Option<&BTreeSet<String>>,
) -> [DoctorCheck; 2] {
    let field = |key| status.and_then(|status| status.get(key));
    let foremand = std::env::current_exe()
        .map(|exe| exe.with_file_name("foremand"))
        .ok()
        .filter(|path| path.is_file());
    let write_fenced = field("seatbelt_write_fence").and_then(serde_json::Value::as_bool);
    let probe = lane_access::LaneSudoProbe {
        primary_user: field("lane_users").and_then(|users| users.get(0)?.as_str()),
        caches_dir: field("caches_dir")
            .and_then(serde_json::Value::as_str)
            .map(Path::new),
        sandbox_profile: (write_fenced == Some(true) && !opts.skip_seatbelt)
            .then(lane_access::smoke_profile)
            .flatten(),
        foremand: foremand.as_deref(),
        home_of: lane_pair::lane_home,
        timeout: opts.timeout,
    };
    let observed = RefCell::new(Vec::new());
    let root_access = lane_access::probe_lane_root_access(
        status,
        routed_keys,
        lane_access::lookup_lane,
        |user, credentials| {
            let findings = probe.check(user, credentials, run_command_bounded)?;
            observed.borrow_mut().push((user.to_owned(), findings));
            Ok(())
        },
        lane_access::check_path_access,
    );
    let environment =
        lane_access::probe_lane_environment(status, &observed.into_inner(), |users| {
            cfg!(target_os = "macos").then(|| {
                lane_access::audit_pf_anchor(Path::new(lane_access::PF_ANCHOR_PATH), 0, users)
            })
        });
    [root_access, environment]
}

/// Executes all synchronous `foreman doctor` probes and builds a typed [`DoctorReport`].
pub fn run_doctor_checks(opts: &DoctorOptions) -> DoctorReport {
    let euid = current_euid();
    let mut checks = Vec::with_capacity(20);

    let (mut foremand_check, status_json) = probe_foremand_socket(opts, euid);
    let mut lane_check = probe_foremand_lane_socket(opts, status_json.as_ref(), euid);
    let rundir_check = cfg!(target_os = "macos").then(|| {
        let launchd_dir = &opts.host_paths.launchd_system_dir;
        let rundir = discover_boot_rundir(status_json.as_ref(), euid, launchd_dir);
        let owner = opts.host_paths.launchd_owner();
        report_rundir_findings(&mut foremand_check, &mut lane_check, &rundir, owner);
        probe_rundir(&rundir, owner, &SystemAccounts)
    });
    checks.push(foremand_check);
    checks.push(lane_check);
    checks.push(probe_github_sync(status_json.as_ref()));
    checks.extend(probe_host_profile(status_json.as_ref()));
    checks.push(probe_recent_launch_failures(status_json.as_ref()));
    #[cfg(target_os = "macos")]
    checks.push(launchd::probe_launchd_process_type(euid, &opts.host_paths));

    checks.push(probe_run_dir(&opts.run_dir, euid));
    checks.extend(rundir_check);
    #[cfg(target_os = "macos")]
    checks.push(launchd::probe_sidecar_launchd(
        &opts.host_paths.launchd_system_dir,
        opts.host_paths.launchd_owner(),
        &RundirRoots::system().log_dir,
        &SystemAccounts,
    ));
    let visual_qa = !visual_qa_disabled(status_json.as_ref());
    let sidecars: Vec<_> = sidecars::probe_sidecars(opts, euid, visual_qa).collect();
    let leftovers = roles::probe_leftover_role_keys(
        &opts.host_paths.pair_system_config_path,
        user_config_path(
            std::env::var_os("XDG_CONFIG_HOME").as_deref(),
            std::env::var_os("HOME").as_deref(),
        ),
        opts.host_paths.pair_system_config_owner_uid,
        &sidecars,
    );
    let workflow_publication = workflow::probe_workflow_publication(&sidecars, || {
        let relay = SocketEndpoint::Relay.sidecar_path_in(&opts.run_dir);
        workflow::read_relay_policy(&relay, euid, opts.timeout)
    });
    checks.extend(sidecars.into_iter().map(|(check, _)| check));
    checks.push(workflow_publication);
    let (host_files, routed_keys) = probe_host_files(&opts.host_paths, visual_qa);
    checks.extend(host_files);
    checks.push(leftovers);

    checks.push(probe_pressure_and_governor(status_json.as_ref()));

    checks.push(probe_tailscale_funnel(opts, status_json.as_ref(), |args| {
        run_command_bounded("tailscale", args, TAILSCALE_CMD_TIMEOUT)
    }));

    checks.push(probe_cow_storage(status_json.as_ref()));
    checks.push(probe_lane_caches(status_json.as_ref(), euid, |name| {
        nix::unistd::User::from_name(name)
            .map(|user| user.map(|user| user.uid.as_raw()))
            .map_err(Into::into)
    }));
    #[cfg(all(feature = "test-support", target_os = "macos"))]
    let spotlight_probe = opts.spotlight_probe;
    #[cfg(not(all(feature = "test-support", target_os = "macos")))]
    let spotlight_probe = probe_spotlight;
    checks.push(spotlight_probe(status_json.as_ref()));
    checks.extend(probe_lane_access(
        opts,
        status_json.as_ref(),
        routed_keys.as_ref(),
    ));
    checks.extend(probe_lane_record(
        status_json.as_ref(),
        read_lane_record(&default_foreman_state_dir().join(lane_pair::RECORD_FILE)),
        env!("CARGO_PKG_VERSION"),
        &lane_pair::lane_home,
    ));

    checks.push(probe_seatbelt(opts, status_json.as_ref()));

    DoctorReport::from_checks(opts.strict, checks)
}

fn rpc_cfg(timeout: Duration, expected_peer_uid: u32) -> SyncRpcConfig {
    SyncRpcConfig {
        read_timeout: Some(timeout),
        write_timeout: Some(timeout),
        max_frame_bytes: MAX_CONTROL_FRAME_BYTES,
        expected_peer_uid: Some(expected_peer_uid),
    }
}

#[cfg(test)]
#[path = "../../tests/integration/doctor_checks.rs"]
mod tests;
