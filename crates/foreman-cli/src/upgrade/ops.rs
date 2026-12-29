use std::ffi::OsStr;
use std::fs;
use std::io::{self, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use foreman_ipc::peer::resolve_sidecar_expected_peer_uid;
use foreman_ipc::privilege::rundir::{Accounts, DirOwner, SystemAccounts};
use foreman_ipc::{IpcError, SyncRpcConfig, SyncUnixRpcClient};
use foreman_protocol::{ERR_UNKNOWN_OP, SocketEndpoint, StatusParams};
use serde_json::{Value, json};

use super::archive::GhReleaseInfo;
use super::install::{ElevatedOperation, SystemAsset, elevated_install};
use super::lane_pair;
use super::services::ServiceTarget;
use super::sidecars::{SidecarCallError, SidecarReply};
use crate::RpcOptions;
use crate::doctor::run_command_bounded;
use crate::rpc_client::RpcClientError;

const SOURCE_DIGEST_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CmdOutput {
    pub(crate) exit_code: i32,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
}

pub(super) trait UpgradeOps {
    /// `foremand` status, or `None` when it is not running.
    fn query_status(&self, rpc: &RpcOptions<'_>) -> Result<Option<Value>, String>;
    fn foremand_version(&self, rpc: &RpcOptions<'_>) -> Result<String, String>;
    fn resolve_release(
        &self,
        repo: &str,
        requested_version: Option<&str>,
    ) -> Result<GhReleaseInfo, String>;
    fn download_release_assets(
        &self,
        repo: &str,
        version: &str,
        assets: &[&str],
        dir: &Path,
    ) -> Result<(), String>;
    fn list_tar_entries(&self, archive: &Path) -> Result<Vec<String>, String>;
    fn list_tar_verbose(&self, archive: &Path) -> Result<Vec<String>, String>;
    fn extract_tar(&self, archive: &Path, dest: &Path) -> Result<(), String>;
    fn is_prefix_writable(&self, prefix: &Path) -> bool;
    fn install_elevated(
        &self,
        operation: ElevatedOperation,
        verified_bundle: &Path,
        json_mode: bool,
    ) -> Result<(), String>;
    fn command_on_path(&self, bin: &str, path_env: &str) -> bool;
    fn run_node_installer(
        &self,
        install_mjs: &Path,
        args: &[&str],
        path_env: &str,
    ) -> Result<CmdOutput, String>;
    fn run_host_command(&self, argv: &[String], path_env: &str) -> Result<CmdOutput, String>;
    fn lane_home(&self, user: &str) -> Result<Option<PathBuf>, String>;
    fn accounts(&self) -> &dyn Accounts;
    fn system_asset_owner(&self) -> DirOwner;
    fn replace_system_asset(
        &self,
        staged: &Path,
        dest: &Path,
        asset: SystemAsset,
        json_mode: bool,
    ) -> Result<(), String>;
    /// Runs `helper --source-digest`. The caller must have checked that it trusts the file.
    fn helper_source_digest(&self, helper: &Path) -> Result<CmdOutput, String>;
    /// Calls a parameterless `op` on a sidecar socket after checking the peer UID.
    fn call_sidecar(
        &self,
        endpoint: SocketEndpoint,
        socket: &Path,
        op: &str,
        timeout: Duration,
    ) -> Result<SidecarReply, SidecarCallError>;
    fn run_as_lane(&self, user: &str, args: &[String]) -> Result<CmdOutput, String>;
    fn is_service_loaded(&self, svc: &ServiceTarget) -> Result<bool, String>;
    fn run_service_command(
        &self,
        use_sudo: bool,
        program: &str,
        args: &[&OsStr],
        json_mode: bool,
    ) -> Result<(), String>;
    fn run_doctor(
        &self,
        foreman_bin: &Path,
        socket: Option<&Path>,
        timeout_ms: Option<u64>,
    ) -> Result<CmdOutput, String>;
    fn sleep(&self, dur: Duration);
    fn now(&self) -> Instant;
}

pub(super) struct RealUpgradeOps;

impl UpgradeOps for RealUpgradeOps {
    fn query_status(&self, rpc: &RpcOptions<'_>) -> Result<Option<Value>, String> {
        match rpc.call_unary_raw("status", &StatusParams { repo: None }) {
            Ok(val) => Ok(Some(val)),
            Err(RpcClientError::MissingSocketPath) => Ok(None),
            Err(RpcClientError::Ipc(
                IpcError::Connect {
                    source: ref err, ..
                }
                | IpcError::IoPath {
                    source: ref err, ..
                }
                | IpcError::Io(ref err),
            )) if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
            {
                Ok(None)
            }
            Err(err) => Err(err.to_string()),
        }
    }

    fn foremand_version(&self, rpc: &RpcOptions<'_>) -> Result<String, String> {
        let ping = rpc
            .call_unary_raw("ping", &json!({}))
            .map_err(|err| err.to_string())?;
        ping["version"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| "foremand did not report its version".to_owned())
    }

    fn resolve_release(
        &self,
        repo: &str,
        requested_version: Option<&str>,
    ) -> Result<GhReleaseInfo, String> {
        let mut cmd = Command::new("gh");
        cmd.arg("release").arg("view");
        if let Some(ver) = requested_version {
            cmd.arg(format!("v{ver}"));
        }
        cmd.arg(format!("--repo={repo}"))
            .args(["--json", "tagName,isDraft,assets"]);
        let out = run_captured(&mut cmd, "gh release view")?;
        if out.exit_code != 0 {
            let detail = first_non_empty(&out.stderr, &out.stdout);
            return Err(format!(
                "gh release view exited {}: {detail}",
                out.exit_code
            ));
        }
        serde_json::from_str::<GhReleaseInfo>(&out.stdout)
            .map_err(|e| format!("invalid JSON from gh release view: {e}"))
    }

    fn download_release_assets(
        &self,
        repo: &str,
        version: &str,
        assets: &[&str],
        dir: &Path,
    ) -> Result<(), String> {
        let mut cmd = Command::new("gh");
        cmd.args(["release", "download", &format!("v{version}")])
            .arg(format!("--repo={repo}"))
            .arg("--dir")
            .arg(dir);
        for asset in assets {
            cmd.arg("--pattern").arg(asset);
        }
        let out = run_captured(&mut cmd, "gh release download")?;
        if out.exit_code != 0 {
            let detail = first_non_empty(&out.stderr, &out.stdout);
            return Err(format!(
                "gh release download exited {}: {detail}",
                out.exit_code
            ));
        }
        Ok(())
    }

    fn list_tar_entries(&self, archive: &Path) -> Result<Vec<String>, String> {
        let mut cmd = Command::new("tar");
        cmd.arg("-tzf").arg(archive);
        let out = run_captured(&mut cmd, "tar -tzf")?;
        if out.exit_code != 0 {
            let detail = first_non_empty(&out.stderr, &out.stdout);
            return Err(format!("tar -tzf exited {}: {detail}", out.exit_code));
        }
        Ok(out
            .stdout
            .lines()
            .map(|line| line.trim_end_matches('\r').to_owned())
            .collect())
    }

    fn list_tar_verbose(&self, archive: &Path) -> Result<Vec<String>, String> {
        let mut cmd = Command::new("tar");
        cmd.arg("-tvzf").arg(archive);
        let out = run_captured(&mut cmd, "tar -tvzf")?;
        if out.exit_code != 0 {
            let detail = first_non_empty(&out.stderr, &out.stdout);
            return Err(format!("tar -tvzf exited {}: {detail}", out.exit_code));
        }
        Ok(out
            .stdout
            .lines()
            .map(|line| line.trim_end_matches('\r').to_owned())
            .collect())
    }

    fn extract_tar(&self, archive: &Path, dest: &Path) -> Result<(), String> {
        let mut cmd = Command::new("tar");
        cmd.arg("-xpzf")
            .arg(archive)
            .arg("--no-same-owner")
            .arg("-C")
            .arg(dest);
        let out = run_captured(&mut cmd, "tar -xpzf")?;
        if out.exit_code != 0 {
            let detail = first_non_empty(&out.stderr, &out.stdout);
            return Err(format!("tar -xpzf exited {}: {detail}", out.exit_code));
        }
        Ok(())
    }

    fn is_prefix_writable(&self, prefix: &Path) -> bool {
        let bin_writable = super::paths::probe_dir_or_ancestor_writable(&prefix.join("bin"));
        let share_writable = super::paths::probe_dir_or_ancestor_writable(&prefix.join("share"));
        let share_foreman = prefix.join("share").join("foreman");
        let existing_share_writable = if fs::symlink_metadata(&share_foreman).is_ok() {
            super::paths::probe_dir_or_ancestor_writable(&share_foreman)
        } else {
            true
        };
        bin_writable && share_writable && existing_share_writable
    }

    fn install_elevated(
        &self,
        operation: ElevatedOperation,
        verified_bundle: &Path,
        json_mode: bool,
    ) -> Result<(), String> {
        elevated_install(operation, verified_bundle, json_mode)
    }

    fn command_on_path(&self, bin: &str, path_env: &str) -> bool {
        find_executable_on_path(bin, path_env).is_some()
    }

    fn run_node_installer(
        &self,
        install_mjs: &Path,
        args: &[&str],
        path_env: &str,
    ) -> Result<CmdOutput, String> {
        let mut cmd = Command::new("node");
        cmd.arg(install_mjs).args(args).env("PATH", path_env);
        run_captured(&mut cmd, "node install.mjs")
    }

    fn run_host_command(&self, argv: &[String], path_env: &str) -> Result<CmdOutput, String> {
        let Some((program, rest)) = argv.split_first() else {
            return Err("empty host command argv".to_owned());
        };
        let mut cmd = Command::new(program);
        cmd.args(rest).env("PATH", path_env);
        run_captured(&mut cmd, program)
    }

    fn accounts(&self) -> &dyn Accounts {
        &SystemAccounts
    }

    fn system_asset_owner(&self) -> DirOwner {
        DirOwner { uid: 0, gid: 0 }
    }

    fn replace_system_asset(
        &self,
        staged: &Path,
        dest: &Path,
        asset: SystemAsset,
        json_mode: bool,
    ) -> Result<(), String> {
        super::install::replace_system_asset(
            staged,
            dest,
            self.system_asset_owner(),
            asset,
            |program, args| self.run_service_command(true, program, args, json_mode),
        )
    }

    fn lane_home(&self, user: &str) -> Result<Option<PathBuf>, String> {
        lane_pair::lane_home(user)
    }

    fn helper_source_digest(&self, helper: &Path) -> Result<CmdOutput, String> {
        let program = helper
            .to_str()
            .ok_or_else(|| format!("{} is not a UTF-8 path", helper.display()))?;
        run_command_bounded(program, &["--source-digest"], SOURCE_DIGEST_TIMEOUT)
            .map(|out| CmdOutput {
                exit_code: out.code,
                stdout: out.stdout,
                stderr: out.stderr,
            })
            .map_err(|err| format!("cannot run {program}: {err}"))
    }

    fn call_sidecar(
        &self,
        endpoint: SocketEndpoint,
        socket: &Path,
        op: &str,
        timeout: Duration,
    ) -> Result<SidecarReply, SidecarCallError> {
        let uid = resolve_sidecar_expected_peer_uid(socket, endpoint, None)
            .map_err(|err| SidecarCallError::Failed(err.to_string()))?;
        let config = SyncRpcConfig {
            read_timeout: Some(timeout),
            write_timeout: Some(timeout),
            expected_peer_uid: Some(uid),
            ..SyncRpcConfig::default()
        };
        let mut client = SyncUnixRpcClient::connect(socket, config).map_err(sidecar_error)?;
        let peer_pid = client
            .peer_credentials()
            .ok()
            .and_then(|peer| u32::try_from(peer.pid?).ok());
        let result = client.call(op, json!({})).map_err(sidecar_error)?;
        Ok(SidecarReply { peer_pid, result })
    }

    fn run_as_lane(&self, user: &str, args: &[String]) -> Result<CmdOutput, String> {
        let mut argv = lane_pair::sudo_env(user).to_vec();
        argv.extend(args.iter().map(String::as_str));
        let out = run_command_bounded("/usr/bin/sudo", &argv, lane_pair::LANE_COMMAND_TIMEOUT)
            .map_err(|err| err.to_string())?;
        if out.code != 0
            && out.stdout.is_empty()
            && out.stderr.lines().any(|line| line.starts_with("sudo:"))
        {
            return Err(format!("sudo exited {}: {}", out.code, out.stderr.trim()));
        }
        Ok(CmdOutput {
            exit_code: out.code,
            stdout: out.stdout,
            stderr: out.stderr,
        })
    }

    fn is_service_loaded(&self, svc: &ServiceTarget) -> Result<bool, String> {
        let mut cmd = Command::new(svc.program);
        match svc.program {
            "launchctl" => {
                let target = svc.launchd_target()?;
                cmd.arg("print").arg(target);
            }
            "systemctl" => {
                if !svc.use_sudo {
                    cmd.arg("--user");
                }
                cmd.args(["is-active", "--quiet"]).arg(&svc.label);
            }
            other => {
                return Err(format!("unsupported service manager {other:?}"));
            }
        }
        let out = run_captured(&mut cmd, svc.program)?;
        Ok(out.exit_code == 0)
    }

    fn run_service_command(
        &self,
        use_sudo: bool,
        program: &str,
        args: &[&OsStr],
        json_mode: bool,
    ) -> Result<(), String> {
        let argv = || args.join(OsStr::new(" ")).to_string_lossy().into_owned();
        if use_sudo && foreman_ipc::current_euid() != 0 {
            let _ = io::stdout().flush();
            let _ = io::stderr().flush();
            let status = elevated_service_command(program, args, json_mode)
                .status()
                .map_err(|e| format!("failed to execute sudo {program}: {e}"))?;
            if !status.success() {
                return Err(format!(
                    "sudo {program} {} exited {}",
                    argv(),
                    status.code().unwrap_or(-1)
                ));
            }
            return Ok(());
        }
        let mut cmd = Command::new(program);
        cmd.args(args);
        let out = run_captured(&mut cmd, program)?;
        if out.exit_code != 0 {
            let detail = first_non_empty(&out.stderr, &out.stdout);
            return Err(format!(
                "{program} {} exited {}: {detail}",
                argv(),
                out.exit_code
            ));
        }
        Ok(())
    }

    fn run_doctor(
        &self,
        foreman_bin: &Path,
        socket: Option<&Path>,
        timeout_ms: Option<u64>,
    ) -> Result<CmdOutput, String> {
        let mut cmd = Command::new(foreman_bin);
        if let Some(sock) = socket {
            cmd.arg("--socket").arg(sock);
        }
        if let Some(ms) = timeout_ms {
            cmd.arg("--timeout-ms").arg(ms.to_string());
        }
        cmd.args(["doctor", "--json"]);
        run_captured(&mut cmd, "foreman doctor")
    }

    fn sleep(&self, dur: Duration) {
        std::thread::sleep(dur);
    }

    fn now(&self) -> Instant {
        Instant::now()
    }
}

fn elevated_service_command(program: &str, args: &[&OsStr], json_mode: bool) -> Command {
    let mut cmd = Command::new("/usr/bin/sudo");
    cmd.arg("--")
        .arg(program)
        .args(args)
        .stdin(Stdio::inherit())
        .stderr(Stdio::inherit())
        .stdout(interactive_stdout(json_mode));
    cmd
}

fn sidecar_error(err: IpcError) -> SidecarCallError {
    match &err {
        IpcError::Connect { source, .. }
            if matches!(
                source.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            SidecarCallError::Unreachable(err.to_string())
        }
        IpcError::Remote { code, .. } if code == ERR_UNKNOWN_OP => SidecarCallError::UnknownOp,
        _ => SidecarCallError::Failed(err.to_string()),
    }
}

pub(super) fn interactive_stdout(json_mode: bool) -> Stdio {
    if !json_mode {
        return Stdio::inherit();
    }
    io::stderr()
        .as_fd()
        .try_clone_to_owned()
        .map(Stdio::from)
        .unwrap_or_else(|_| Stdio::null())
}

pub(super) fn run_captured(cmd: &mut Command, label: &str) -> Result<CmdOutput, String> {
    let out = cmd
        .output()
        .map_err(|e| format!("failed to execute {label}: {e}"))?;
    Ok(CmdOutput {
        exit_code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    })
}

pub(super) fn first_non_empty<'a>(primary: &'a str, fallback: &'a str) -> &'a str {
    let p = primary.trim();
    if !p.is_empty() {
        return p;
    }
    let f = fallback.trim();
    if !f.is_empty() {
        return f;
    }
    "no error output"
}

fn find_executable_on_path(bin: &str, path_env: &str) -> Option<PathBuf> {
    for dir in std::env::split_paths(path_env) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(bin);
        if let Ok(meta) = fs::metadata(&candidate)
            && meta.is_file()
            && (meta.mode() & 0o111) != 0
        {
            return Some(candidate);
        }
    }
    None
}

#[cfg(test)]
#[path = "../../tests/integration/upgrade/ops.rs"]
mod tests;
