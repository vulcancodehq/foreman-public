mod archives;
mod assets;
mod install;
mod lane;
mod rundir_checks;
mod sidecar_migration;
mod sidecar_restart;
mod system_helpers;
mod workflow;

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, chown, symlink};
use std::os::unix::net::UnixListener;
use std::process::Command;
use std::time::{Duration, Instant};

use foreman_ipc::privilege::rundir::{Accounts, HelperRequest};
use foreman_ipc::{IpcError, read_frame_sync, write_frame_sync};
use foreman_protocol::{
    EXIT_USAGE_OR_ERROR, HarnessKind, MAX_CONTROL_FRAME_BYTES, RpcRequest, RpcResponse,
    SocketEndpoint,
};
use serde_json::json;
use tempfile::TempDir;

use super::apply::{ActiveLaneInfo, extract_active_lanes};
use super::archive::{
    GhReleaseAsset, GhReleaseInfo, sha256_hex, validate_tar_entries, validate_tar_verbose_entries,
    validate_trusted_tree, verify_extracted_native_bundle, verify_file_sha256,
};
use super::distribution::extract_distribution_to_releases;
use super::install::{
    ElevatedOperation, SystemAsset, copy_dir_recursive, install_native_writable,
    resolve_elevated_installer,
};
use super::services::POST_RESTART_DOCTOR_RETRY_DELAY;
use super::sidecars::{SidecarCallError, SidecarReply};
use super::*;
use crate::lane_pair::testing::{FakeLanes, create_dirs, write_file, write_release};
use crate::posix::quote_posix_argv;

const BUNDLED_RUNDIR_HELPER: &str = "share/foreman/libexec/foreman-rundir-helper";

fn default_args() -> UpgradeArgs {
    UpgradeArgs {
        mode: UpgradeModeFlags::default(),
        release: None,
        repo: DEFAULT_RELEASE_REPO.to_owned(),
        prefix: None,
        releases_dir: None,
        skip_services: false,
        skip_doctor: false,
        force: false,
    }
}

fn test_rpc(json: bool) -> RpcOptions<'static> {
    RpcOptions {
        json,
        socket: None,
        explicit_timeout: None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DoctorCall {
    bin: PathBuf,
    socket: Option<PathBuf>,
    timeout_ms: Option<u64>,
}

type SidecarResult = Result<SidecarReply, SidecarCallError>;

/// Sidecar processes whose identity changes whenever they restart.
#[derive(Default)]
struct FakeSidecars {
    legacy: bool,
    unreachable: bool,
    call_time: Duration,
    sockets: RefCell<BTreeMap<String, Vec<PathBuf>>>,
    boots: RefCell<BTreeMap<String, u32>>,
    scripted: RefCell<BTreeMap<&'static str, VecDeque<SidecarResult>>>,
}

impl FakeSidecars {
    fn boot(&self, sidecar: &str) {
        *self
            .boots
            .borrow_mut()
            .entry(sidecar.to_owned())
            .or_default() += 1;
    }

    fn bootstrap(&self, sidecar: &str, plist: &Path) {
        let plist = plist::Value::from_file(plist).ok();
        let args = plist
            .as_ref()
            .and_then(|plist| plist.as_dictionary()?.get("ProgramArguments")?.as_array());
        let sockets = args.into_iter().flatten().filter_map(|arg| {
            let socket = Path::new(arg.as_string()?);
            socket.strip_prefix("/var/run/foreman").ok()
        });
        let sockets = sockets.map(Path::to_owned).collect();
        self.sockets
            .borrow_mut()
            .insert(sidecar.to_owned(), sockets);
        self.boot(sidecar);
    }

    fn serves(&self, sidecar: &str, socket: &Path) -> bool {
        let sockets = self.sockets.borrow();
        sockets
            .get(sidecar)
            .is_none_or(|named| named.is_empty() || named.iter().any(|name| name == socket))
    }

    fn call(&self, op: &str) -> SidecarResult {
        if let Some(reply) = self
            .scripted
            .borrow_mut()
            .get_mut(op)
            .and_then(VecDeque::pop_front)
        {
            return reply;
        }
        let (sidecar, verb) = op.split_once('.').unwrap();
        let boots = self.boots.borrow().get(sidecar).copied().unwrap_or(0);
        if self.unreachable && boots == 0 {
            return Err(SidecarCallError::Unreachable(
                "connection refused".to_owned(),
            ));
        }
        let mut reply = sidecar_reply(100 + boots, &format!("generation-{boots}"));
        match (verb, self.legacy && boots == 0) {
            ("ping", false) => {}
            ("ping", true) => {
                reply.result = json!({"status": "ok", "generation": "generation-0"});
            }
            ("restart", false) => self.boot(sidecar),
            ("restart", true) if sidecar == "relay" => {
                return Err(SidecarCallError::Failed("forbidden".to_owned()));
            }
            ("restart", true) => return Err(SidecarCallError::UnknownOp),
            _ => panic!("unexpected sidecar operation {op}"),
        }
        Ok(reply)
    }
}

fn sidecar_reply(pid: u32, generation: &str) -> SidecarReply {
    SidecarReply {
        peer_pid: Some(pid),
        result: json!({
            "ok": true, "pid": pid, "generation": generation, "restart_supported": true
        }),
    }
}

struct FakeOps {
    status: RefCell<Result<Option<Value>, String>>,
    status_outs: RefCell<VecDeque<Result<Option<Value>, String>>>,
    lanes: FakeLanes,
    release_result: RefCell<Result<GhReleaseInfo, String>>,
    download_files: RefCell<BTreeMap<String, Vec<u8>>>,
    tar_listings: RefCell<BTreeMap<String, Vec<String>>>,
    tar_verbose: RefCell<BTreeMap<String, Vec<String>>>,
    native_assets: BTreeMap<String, String>,
    prefix_writable: bool,
    sudo_install_ok: bool,
    host_bins: HashSet<String>,
    loaded_services: Option<HashSet<String>>,
    bootout_error: Option<&'static str>,
    unload_polls: usize,
    pending_unloads: RefCell<BTreeMap<String, usize>>,
    node_link_out: CmdOutput,
    node_plan_outs: BTreeMap<String, CmdOutput>,
    host_cmd_fail_on: Option<String>,
    service_fail_on: Option<String>,
    rundir: Option<RundirRoots>,
    absent_account: Option<&'static str>,
    system_uid: u32,
    foremand_version: String,
    sidecars: FakeSidecars,
    doctor_out: CmdOutput,
    doctor_outs: RefCell<VecDeque<CmdOutput>>,
    doctor_lane_record: Option<(PathBuf, lane_pair::LaneRecord)>,

    calls: RefCell<Vec<String>>,
    downloaded_assets: RefCell<Vec<String>>,
    sudo_installs: RefCell<Vec<ElevatedOperation>>,
    observe_elevated_exe: Option<PathBuf>,
    elevated_exe_contents: RefCell<Vec<Option<String>>>,
    bootstrap_failures: Cell<usize>,
    service_calls: RefCell<Vec<(bool, String, Vec<String>)>>,
    restart_log: RefCell<Vec<String>>,
    sidecar_timeouts: RefCell<Vec<(String, Duration)>>,
    digest_queries: RefCell<Vec<(PathBuf, String)>>,
    host_calls: RefCell<Vec<(Vec<String>, String)>>,
    node_calls: RefCell<Vec<(Vec<String>, String)>>,
    status_timeouts: RefCell<Vec<Option<Duration>>>,
    doctor_calls: RefCell<Vec<DoctorCall>>,
    sleep_calls: RefCell<Vec<Duration>>,
    clock: Cell<Instant>,
}

impl FakeOps {
    fn new_happy(ver: &str, target: &str) -> Self {
        let native_tar = format!("foreman-{ver}-{target}.tar.gz");
        let native_sha = format!("{native_tar}.sha256");
        let dist_tar = format!("foreman-distribution-{ver}.tar.gz");
        let dist_sha = format!("{dist_tar}.sha256");

        let native_bytes = b"synthetic-native-tarball".to_vec();
        let dist_bytes = b"synthetic-dist-tarball".to_vec();

        let mut files = BTreeMap::new();
        files.insert(
            native_sha,
            format!("{}  {native_tar}\n", sha256_hex(&native_bytes)).into_bytes(),
        );
        files.insert(native_tar.clone(), native_bytes);
        files.insert(
            dist_sha,
            format!("{}  {dist_tar}\n", sha256_hex(&dist_bytes)).into_bytes(),
        );
        files.insert(dist_tar.clone(), dist_bytes);

        let mut listings = BTreeMap::new();
        let mut verbose = BTreeMap::new();
        let mut native_entries: Vec<String> = NATIVE_BINARIES
            .iter()
            .map(|b| format!("foreman-{ver}-{target}/bin/{b}"))
            .collect();
        native_entries.push(format!(
            "foreman-{ver}-{target}/share/foreman/scripts/qa/capture-shim.mjs"
        ));
        let mut native_verb: Vec<String> = NATIVE_BINARIES
            .iter()
            .map(|b| {
                format!("-rwxr-xr-x 0 root wheel 1234 Dec 13 00:00 foreman-{ver}-{target}/bin/{b}")
            })
            .collect();
        native_verb.push(format!(
            "-rw-r--r-- 0 root wheel 42 Dec 13 00:00 foreman-{ver}-{target}/share/foreman/scripts/qa/capture-shim.mjs"
        ));
        listings.insert(native_tar.clone(), native_entries);
        verbose.insert(native_tar, native_verb);

        listings.insert(
            dist_tar.clone(),
            vec![
                format!("foreman-distribution-{ver}/"),
                format!("foreman-distribution-{ver}/install.mjs"),
                format!("foreman-distribution-{ver}/release.json"),
            ],
        );
        verbose.insert(
            dist_tar,
            vec![
                format!("drwxr-xr-x 0 root wheel 0 Dec 13 00:00 foreman-distribution-{ver}/"),
                format!(
                    "-rw-r--r-- 0 root wheel 100 Dec 13 00:00 foreman-distribution-{ver}/install.mjs"
                ),
                format!(
                    "-rw-r--r-- 0 root wheel 50 Dec 13 00:00 foreman-distribution-{ver}/release.json"
                ),
            ],
        );

        let mut plan_outs = BTreeMap::new();
        for kind in HarnessKind::ALL {
            let host = kind.as_str();
            let (install_cmds, rollback_cmds) = if *kind == HarnessKind::Agy {
                (
                    json!([[host, "plugin", "install", "/dist/agy/plugins/pair"]]),
                    json!([[host, "plugin", "install", "/prev/agy/plugins/pair"]]),
                )
            } else {
                (
                    json!([
                        [
                            host,
                            "plugin",
                            "marketplace",
                            "add",
                            format!("/dist/{host}")
                        ],
                        [host, "plugin", "install", "pair@vulcancode-local"]
                    ]),
                    json!([[
                        host,
                        "plugin",
                        "marketplace",
                        "add",
                        format!("/prev/{host}")
                    ]]),
                )
            };
            plan_outs.insert(
                host.to_owned(),
                CmdOutput {
                    exit_code: 0,
                    stdout: json!({
                        "host": host,
                        "install": install_cmds,
                        "rollback": rollback_cmds
                    })
                    .to_string(),
                    stderr: String::new(),
                },
            );
        }

        Self {
            status: RefCell::new(Ok(None)),
            status_outs: RefCell::default(),
            lanes: FakeLanes::default(),
            release_result: RefCell::new(Ok(GhReleaseInfo {
                tag_name: format!("v{ver}"),
                is_draft: false,
                assets: files.iter().map(|(name, bytes)| GhReleaseAsset {
                    name: name.clone(),
                    state: Some("uploaded".to_owned()),
                    size: Some(bytes.len() as u64),
                }).collect(),
            })),
            download_files: RefCell::new(files),
            tar_listings: RefCell::new(listings),
            tar_verbose: RefCell::new(verbose),
            native_assets: BTreeMap::from([(
                BUNDLED_RUNDIR_HELPER.to_owned(),
                "rundir-helper".to_owned(),
            )]),
            prefix_writable: true,
            sudo_install_ok: true,
            host_bins: HarnessKind::ALL
                .iter()
                .map(|h| h.as_str().to_owned())
                .collect(),
            loaded_services: None,
            bootout_error: None,
            unload_polls: 0,
            pending_unloads: RefCell::new(BTreeMap::new()),
            node_link_out: CmdOutput {
                exit_code: 0,
                stdout: json!({
                    "dryRun": false,
                    "root": "/dist",
                    "links": [
                        {"skill": "shape-product", "path": "/h/.agents/skills/shape-product", "target": "/dist/skills/shape-product", "status": "applied", "detail": "linked"}
                    ]
                })
                .to_string(),
                stderr: String::new(),
            },
            node_plan_outs: plan_outs,
            host_cmd_fail_on: None,
            service_fail_on: None,
            rundir: None,
            absent_account: Some("vulcan-qa"),
            system_uid: current_euid(),
            foremand_version: ver.to_owned(),
            sidecars: FakeSidecars::default(),
            doctor_out: CmdOutput {
                exit_code: 0,
                stdout: json!({
                    "ok": true,
                    "strict": false,
                    "summary": {"pass": 13, "warn": 0, "fail": 0, "skip": 0},
                    "checks": []
                })
                .to_string(),
                stderr: String::new(),
            },
            doctor_outs: RefCell::new(VecDeque::new()),
            doctor_lane_record: None,
            calls: RefCell::new(Vec::new()),
            downloaded_assets: RefCell::default(),
            sudo_installs: RefCell::new(Vec::new()),
            observe_elevated_exe: None,
            elevated_exe_contents: RefCell::new(Vec::new()),
            bootstrap_failures: Cell::new(0),
            service_calls: RefCell::new(Vec::new()),
            restart_log: RefCell::default(),
            sidecar_timeouts: RefCell::default(),
            digest_queries: RefCell::default(),
            host_calls: RefCell::new(Vec::new()),
            node_calls: RefCell::new(Vec::new()),
            status_timeouts: RefCell::default(),
            doctor_calls: RefCell::new(Vec::new()),
            sleep_calls: RefCell::new(Vec::new()),
            clock: Cell::new(Instant::now()),
        }
    }
}

impl FakeOps {
    fn advance(&self, elapsed: Duration) {
        self.clock.set(self.clock.get() + elapsed);
    }
}

impl Accounts for FakeOps {
    fn user_exists(&self, _uid: u32) -> Result<bool, IpcError> {
        Ok(true)
    }

    fn service(&self, user: &str) -> Result<Option<DirOwner>, IpcError> {
        let installed = self
            .rundir
            .as_ref()
            .filter(|_| self.absent_account != Some(user));
        Ok(installed.map(|roots| roots.owner))
    }
}

impl UpgradeOps for FakeOps {
    fn query_status(&self, rpc: &RpcOptions<'_>) -> Result<Option<Value>, String> {
        self.calls.borrow_mut().push("query_status".to_owned());
        self.status_timeouts.borrow_mut().push(rpc.explicit_timeout);
        self.status_outs
            .borrow_mut()
            .pop_front()
            .unwrap_or_else(|| self.status.borrow().clone())
    }

    fn foremand_version(&self, _rpc: &RpcOptions<'_>) -> Result<String, String> {
        Ok(self.foremand_version.clone())
    }

    fn resolve_release(
        &self,
        repo: &str,
        requested_version: Option<&str>,
    ) -> Result<GhReleaseInfo, String> {
        self.calls.borrow_mut().push(format!(
            "resolve_release:{repo}:{}",
            requested_version.unwrap_or("latest")
        ));
        self.release_result.borrow().clone()
    }

    fn download_release_assets(
        &self,
        _repo: &str,
        _version: &str,
        assets: &[&str],
        dir: &Path,
    ) -> Result<(), String> {
        self.calls.borrow_mut().push("download".to_owned());
        self.downloaded_assets
            .borrow_mut()
            .extend(assets.iter().copied().map(str::to_owned));
        let files = self.download_files.borrow();
        for asset in assets {
            if let Some(bytes) = files.get(*asset) {
                fs::write(dir.join(asset), bytes).map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    }

    fn list_tar_entries(&self, archive: &Path) -> Result<Vec<String>, String> {
        let name = archive.file_name().unwrap().to_str().unwrap();
        self.tar_listings
            .borrow()
            .get(name)
            .cloned()
            .ok_or_else(|| format!("missing fake tar listing for {name}"))
    }

    fn list_tar_verbose(&self, archive: &Path) -> Result<Vec<String>, String> {
        let name = archive.file_name().unwrap().to_str().unwrap();
        self.tar_verbose
            .borrow()
            .get(name)
            .cloned()
            .ok_or_else(|| format!("missing fake verbose tar listing for {name}"))
    }

    fn extract_tar(&self, archive: &Path, dest: &Path) -> Result<(), String> {
        let name = archive.file_name().unwrap().to_str().unwrap();
        if name.starts_with("foreman-distribution-") {
            let top = name.strip_suffix(".tar.gz").unwrap();
            write_release(&dest.join(top), top);
        } else {
            let top = name.strip_suffix(".tar.gz").unwrap();
            let root = dest.join(top);
            for bin in NATIVE_BINARIES {
                let body = format!("#!/bin/sh\necho {bin}\n");
                write_file(&root.join("bin").join(bin), &body, 0o755);
            }
            let skill = root.join("share/foreman/skills/foreman/SKILL.md");
            write_file(&skill, "---\nname: foreman\n---\n", 0o644);
            let shim = root.join("share/foreman/scripts/qa/capture-shim.mjs");
            write_file(&shim, "// new shim\n", 0o644);
            for (path, contents) in &self.native_assets {
                write_file(&root.join(path), contents, 0o644);
            }
        }
        Ok(())
    }

    fn is_prefix_writable(&self, _prefix: &Path) -> bool {
        self.prefix_writable
    }

    fn install_elevated(
        &self,
        operation: ElevatedOperation,
        verified_bundle: &Path,
        _json_mode: bool,
    ) -> Result<(), String> {
        self.calls.borrow_mut().push("sudo_install".to_owned());
        if let Some(exe) = &self.observe_elevated_exe {
            let exe = resolve_elevated_installer(exe.canonicalize(), verified_bundle)?;
            self.elevated_exe_contents
                .borrow_mut()
                .push(fs::read_to_string(exe).ok());
        }
        self.sudo_installs.borrow_mut().push(operation.clone());
        if !self.sudo_install_ok {
            return Err("sudo authentication failed".to_owned());
        }
        let ElevatedOperation::Native { bundle, prefix } = operation else {
            panic!("native install must use the verified bundle");
        };
        install_native_writable(&bundle, &prefix)
    }

    fn command_on_path(&self, bin: &str, _path_env: &str) -> bool {
        self.host_bins.contains(bin)
    }

    fn run_node_installer(
        &self,
        install_mjs: &Path,
        args: &[&str],
        path_env: &str,
    ) -> Result<CmdOutput, String> {
        let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        self.node_calls
            .borrow_mut()
            .push((owned, path_env.to_owned()));
        match args.first().copied() {
            Some("verify") => {
                let receipt = fs::read(install_mjs.with_file_name("release.json"))
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
                let valid =
                    install_mjs.is_file() && receipt.is_some_and(|r| r["files"].is_object());
                Ok(CmdOutput {
                    exit_code: i32::from(!valid),
                    stdout: String::new(),
                    stderr: if valid {
                        String::new()
                    } else {
                        "invalid distribution".to_owned()
                    },
                })
            }
            Some("link-skills") => Ok(self.node_link_out.clone()),
            Some("plan") => {
                let host = args.get(1).copied().unwrap_or("");
                self.node_plan_outs
                    .get(host)
                    .cloned()
                    .ok_or_else(|| format!("no fake plan for {host}"))
            }
            other => Err(format!("unexpected install.mjs command: {other:?}")),
        }
    }

    fn run_host_command(&self, argv: &[String], path_env: &str) -> Result<CmdOutput, String> {
        self.host_calls
            .borrow_mut()
            .push((argv.to_vec(), path_env.to_owned()));
        if let Some(ref fail_token) = self.host_cmd_fail_on
            && argv.iter().any(|a| a.contains(fail_token))
        {
            return Ok(CmdOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: format!("simulated failure on {fail_token}"),
            });
        }
        Ok(CmdOutput {
            exit_code: 0,
            stdout: "ok\n".to_owned(),
            stderr: String::new(),
        })
    }

    fn accounts(&self) -> &dyn Accounts {
        self
    }

    fn system_asset_owner(&self) -> DirOwner {
        DirOwner {
            uid: self.system_uid,
            gid: current_egid(),
        }
    }

    fn replace_system_asset(
        &self,
        staged: &Path,
        dest: &Path,
        asset: SystemAsset,
        json: bool,
    ) -> Result<(), String> {
        super::install::replace_system_asset(
            staged,
            dest,
            self.system_asset_owner(),
            asset,
            |program, args| self.run_service_command(true, program, args, json),
        )
    }

    fn lane_home(&self, user: &str) -> Result<Option<PathBuf>, String> {
        Ok(self.lanes.homes.get(user).cloned())
    }

    fn helper_source_digest(&self, helper: &Path) -> Result<CmdOutput, String> {
        let contents = fs::read_to_string(helper).map_err(|err| err.to_string())?;
        self.digest_queries
            .borrow_mut()
            .push((helper.to_owned(), contents.clone()));
        let (exit_code, stdout) = match contents.split_once(' ') {
            Some((kind @ ("digest" | "failing"), rest)) => (
                i32::from(kind == "failing"),
                format!("{}\n", rest.lines().next().unwrap()),
            ),
            Some(("legacy", _)) => (2, String::new()),
            _ => (0, format!("{}\n", sha256_hex(contents.as_bytes()))),
        };
        Ok(CmdOutput {
            exit_code,
            stdout,
            stderr: String::new(),
        })
    }

    fn call_sidecar(
        &self,
        endpoint: SocketEndpoint,
        socket: &Path,
        op: &str,
        timeout: Duration,
    ) -> Result<SidecarReply, SidecarCallError> {
        assert_eq!(socket.file_name().unwrap(), endpoint.filename());
        self.restart_log.borrow_mut().push(op.to_owned());
        self.sidecar_timeouts
            .borrow_mut()
            .push((op.to_owned(), timeout));
        self.advance(self.sidecars.call_time.min(timeout));
        let (sidecar, _) = op.split_once('.').unwrap();
        let known = self.rundir.as_ref();
        let relative = known.and_then(|roots| socket.strip_prefix(&roots.run_dir).ok());
        if relative.is_some_and(|socket| !self.sidecars.serves(sidecar, socket)) {
            return Err(SidecarCallError::Unreachable("no such socket".to_owned()));
        }
        self.sidecars.call(op)
    }

    fn run_as_lane(&self, user: &str, args: &[String]) -> Result<CmdOutput, String> {
        self.lanes.run(user, args)
    }

    fn is_service_loaded(&self, svc: &ServiceTarget) -> Result<bool, String> {
        if let Some(polls) = self.pending_unloads.borrow_mut().get_mut(&svc.label) {
            let loaded = *polls > 0;
            *polls = polls.saturating_sub(1);
            return Ok(loaded);
        }
        match &self.loaded_services {
            None => Ok(true),
            Some(set) => Ok(set.contains(&svc.label)),
        }
    }

    fn run_service_command(
        &self,
        use_sudo: bool,
        program: &str,
        args: &[&OsStr],
        _json_mode: bool,
    ) -> Result<(), String> {
        let args: Vec<_> = args
            .iter()
            .map(|arg| arg.to_str().unwrap().to_owned())
            .collect();
        self.service_calls
            .borrow_mut()
            .push((use_sudo, program.to_owned(), args.clone()));
        if program == "launchctl" {
            self.restart_log.borrow_mut().push(args[..2].join(" "));
        }
        let remaining = self.bootstrap_failures.get();
        if remaining > 0 && args.first().is_some_and(|arg| arg == "bootstrap") {
            self.bootstrap_failures.set(remaining - 1);
            return Err("launchd is still tearing down the previous service".to_owned());
        }
        if let Some(ref fail_on) = self.service_fail_on
            && args.iter().any(|a| a.contains(fail_on))
        {
            return Err(format!("failed restarting {fail_on}"));
        }
        let result = match program {
            "/usr/bin/install" if args[0] == "-d" => {
                assert_eq!(args[1..8], ["-o", "0", "-g", "0", "-m", "0755", "--"]);
                args[8..].iter().try_for_each(|dir| {
                    fs::create_dir(dir)?;
                    fs::set_permissions(dir, fs::Permissions::from_mode(0o755))
                })
            }
            "/usr/bin/install" => {
                let mode = u32::from_str_radix(&args[5], 8).unwrap();
                fs::copy(&args[7], &args[8])
                    .and_then(|_| fs::set_permissions(&args[8], fs::Permissions::from_mode(mode)))
            }
            "/bin/mv" => fs::rename(&args[2], &args[3]),
            "/bin/rm" => fs::remove_file(&args[2]),
            "/bin/chmod" => {
                let status = Command::new(program).args(&args).status().unwrap();
                assert!(status.success(), "{args:?}");
                Ok(())
            }
            _ if args.first().is_some_and(|arg| {
                ["--run-dir", "--remove-flat-sockets"].contains(&arg.as_str())
            }) =>
            {
                let roots = self.rundir.as_ref().expect("rundir fixture");
                return HelperRequest::from_args(args.iter().map(OsString::from))?
                    .run(roots, self)
                    .map_err(|err| err.to_string());
            }
            "launchctl" if args[0] == "bootout" => {
                let (_, label) = args[1].rsplit_once('/').unwrap();
                self.pending_unloads
                    .borrow_mut()
                    .insert(label.to_owned(), self.unload_polls);
                if let Some(error) = self.bootout_error {
                    return Err(error.to_owned());
                }
                Ok(())
            }
            "launchctl" if args[0] == "bootstrap" => {
                let label = Path::new(&args[2]).file_stem().unwrap().to_str().unwrap();
                let mut pending = self.pending_unloads.borrow_mut();
                if pending.get(label).is_some_and(|&polls| polls > 0) {
                    return Err("launchd is still tearing down the previous service".to_owned());
                }
                pending.remove(label);
                let name = label.rsplit('.').next().unwrap();
                self.sidecars
                    .bootstrap(name.strip_suffix('d').unwrap(), Path::new(&args[2]));
                Ok(())
            }
            _ => Ok(()),
        };
        result.map_err(|err| err.to_string())
    }

    fn run_doctor(
        &self,
        foreman_bin: &Path,
        socket: Option<&Path>,
        timeout_ms: Option<u64>,
    ) -> Result<CmdOutput, String> {
        self.calls.borrow_mut().push("doctor".to_owned());
        self.doctor_calls.borrow_mut().push(DoctorCall {
            bin: foreman_bin.to_path_buf(),
            socket: socket.map(Path::to_path_buf),
            timeout_ms,
        });
        if let Some(next) = self.doctor_outs.borrow_mut().pop_front() {
            return Ok(next);
        }
        if let Some((path, expected)) = &self.doctor_lane_record {
            let record = fs::read(path)
                .ok()
                .and_then(|bytes| serde_json::from_slice(&bytes).ok());
            if record.as_ref() != Some(expected) {
                return Ok(CmdOutput {
                    exit_code: EXIT_FINDINGS,
                    stdout: String::new(),
                    stderr: "lane record is stale".to_owned(),
                });
            }
        }
        Ok(self.doctor_out.clone())
    }

    fn sleep(&self, dur: Duration) {
        self.sleep_calls.borrow_mut().push(dur);
        self.advance(dur);
    }

    fn now(&self) -> Instant {
        self.clock.get()
    }
}

fn make_env(tmp: &TempDir, platform: Platform) -> UpgradeEnv {
    foreman_protocol::fs::trust_process_temp_dir().unwrap();
    chown(tmp.path(), None, Some(current_egid())).unwrap();
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let home = tmp.path().join("home");
    let temp_dir = tmp.path().join("tmp");
    let launchd = tmp.path().join("LaunchDaemons");
    let systemd = tmp.path().join("systemd");
    for dir in [&home, &temp_dir, &launchd, &systemd] {
        create_dirs(dir);
    }
    let base = tmp.path().canonicalize().unwrap();
    let (host_os, host_arch) = match platform {
        Platform::MacOs => ("macos", "aarch64"),
        Platform::Linux => ("linux", "x86_64"),
    };
    UpgradeEnv {
        current_version: "0.266.5".to_owned(),
        platform,
        host_os: host_os.to_owned(),
        host_arch: host_arch.to_owned(),
        uid: 501,
        gid: 20,
        current_exe: Some(tmp.path().join("prefix/bin/foreman")),
        home: Some(home),
        xdg_config_home: None,
        xdg_data_home: None,
        xdg_state_home: None,
        path_env: "/usr/bin:/bin".to_owned(),
        temp_dir,
        roles_helper: tmp.path().join("roles-helper"),
        rundir_helper: tmp.path().join("libexec/foreman/rundir-helper"),
        rundir_roots: RundirRoots {
            run_dir: base.join("run/foreman"),
            log_dir: base.join("log/foreman"),
            owner: DirOwner {
                uid: current_euid(),
                gid: current_egid(),
            },
        },
        system_launchd_dir: launchd,
        system_systemd_dir: systemd,
        lane_releases_dir: tmp.path().join("shared/releases"),
    }
}

fn lane_status(users: &[&str]) -> RefCell<Result<Option<Value>, String>> {
    RefCell::new(Ok(Some(json!({"lanes": [], "lane_users": users}))))
}

fn lane_marker(ops: &FakeOps, user: &str, host: HarnessKind) -> String {
    fs::read_to_string(ops.lanes.plugin_dir(user, host).join("plugin.json")).unwrap()
}

fn lane_commands(ops: &FakeOps) -> Vec<String> {
    ops.lanes
        .calls
        .borrow()
        .iter()
        .map(|(user, args)| format!("{user}: {}", args.join(" ")))
        .collect()
}

fn step_status<'a>(out: &'a UpgradeOutput, name: &str) -> Option<&'a str> {
    out.steps.iter().find(|s| s.step == name).map(|s| s.status)
}

fn lane_record(env: &UpgradeEnv) -> lane_pair::LaneRecord {
    let state = env.home.as_ref().unwrap().join(".local/state/foreman");
    serde_json::from_slice(&fs::read(state.join(lane_pair::RECORD_FILE)).unwrap()).unwrap()
}
