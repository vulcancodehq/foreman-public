use std::collections::HashMap;
use std::error::Error;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use foreman_github::GitHubClient;
use foreman_ipc::{
    BoundUnixSocket, DEFAULT_LAUNCHD_PATH, DEFAULT_LOG_DIR, DaemonCommonArgs, IpcError,
    LaunchdProcessType, LaunchdSession, LaunchdSpec, PrebindOutcome, SIDECAR_THROTTLE_SECS,
    build_multi_thread_runtime, current_euid, effective_home_dir, init_daemon_tracing,
    parse_octal_mode, prebind_and_drop_privileges, render_launchd_plist, set_private_umask,
    shutdown_signal_pair,
};
use foreman_protocol::{EXIT_OK, EXIT_USAGE_OR_ERROR, QA_FOUNDER_SOCKET, QA_LANE_SOCKET};
use foreman_qad::broker::{DEFAULT_BROKER_RPC_TIMEOUT, UnixQaBrokerClient};
use foreman_qad::config::{
    QadConfig, QadConfigError, USER_CREDENTIALS_REL, load_private_credentials,
    normalize_socket_path,
};
use foreman_qad::diag_client::{
    DEFAULT_DIAG_MAX_TIMEOUT, DEFAULT_DIAG_RPC_GRACE, UnixDiagCaptureExecutor,
};
use foreman_qad::peer::{OsPeerAuthenticator, SystemClock};
use foreman_qad::service::{
    QaAssessor, QadDependencies, QadServer, QadService, QadStartupRecovery,
};
use foreman_qad::vision_backend::{VisionBackend, VisionBackendConfig};
use foreman_store::{SchemaProfile, Store, StoreConfig};
use secrecy::SecretString;

const WAL_CHECKPOINT_INTERVAL: Duration = Duration::from_secs(60);
const PRUNE_INTERVAL: Duration = Duration::from_secs(60);

const LAUNCHD_SPEC: LaunchdSpec<'static> = LaunchdSpec {
    label: "com.vulcancodehq.foreman.qad",
    user_name: Some("vulcan-qa"),
    throttle_interval: Some(SIDECAR_THROTTLE_SECS),
    program_args: &[
        "/usr/local/bin/foreman-qad",
        "--run-as",
        "vulcan-qa",
        "--config",
        "/etc/pair/qad.json",
        "--lane-socket",
        "/var/run/foreman/qa/qa-lane.sock",
        "--founder-socket",
        "/var/run/foreman/qa/qa-founder.sock",
        "--broker-socket",
        "/var/run/foreman/broker/broker.sock",
        "--diag-socket",
        "/var/run/foreman/diag/diag.sock",
    ],
    process_type: LaunchdProcessType::Standard,
    session: LaunchdSession::Inherit,
    env: &[("PATH", DEFAULT_LAUNCHD_PATH)],
    stdout_path: "/var/log/foreman/qad/qad.log",
    stderr_path: "/var/log/foreman/qad/qad.err.log",
};

#[derive(Debug, Parser)]
#[command(
    name = "foreman-qad",
    version,
    about = "Foreman v2 dual-socket isolated visual QA daemon"
)]
struct Cli {
    #[arg(long)]
    lane_socket: Option<PathBuf>,
    #[arg(long)]
    founder_socket: Option<PathBuf>,
    #[arg(long)]
    broker_socket: Option<PathBuf>,
    #[arg(long)]
    diag_socket: Option<PathBuf>,
    #[arg(long)]
    state_db: Option<PathBuf>,
    #[command(flatten)]
    common: DaemonCommonArgs,
    /// Print the system launchd property list and exit.
    #[arg(long)]
    render_launchd: bool,
}

fn main() -> ExitCode {
    set_private_umask();

    let cli = Cli::parse();
    if cli.render_launchd {
        print!("{}", render_launchd_plist(&LAUNCHD_SPEC));
        return ExitCode::from(EXIT_OK as u8);
    }

    init_daemon_tracing(true);

    match run_sync(cli) {
        Ok(()) => ExitCode::from(EXIT_OK as u8),
        Err(err) => {
            tracing::error!(error = %err, "foreman-qad failed");
            ExitCode::from(EXIT_USAGE_OR_ERROR as u8)
        }
    }
}

fn run_sync(cli: Cli) -> Result<(), Box<dyn Error>> {
    let mode = parse_octal_mode(&cli.common.socket_mode)?;
    let lb_raw = cli
        .lane_socket
        .clone()
        .unwrap_or_else(|| PathBuf::from(QA_LANE_SOCKET));
    let fb_raw = cli
        .founder_socket
        .clone()
        .unwrap_or_else(|| PathBuf::from(QA_FOUNDER_SOCKET));
    if cli.common.run_as.is_some() && current_euid() == 0 && is_same_socket(&lb_raw, &fb_raw)? {
        return Err("--lane-socket and --founder-socket must be distinct".into());
    }

    let mut pre = prebind_and_drop_privileges(
        cli.common.run_as.as_deref(),
        &[lb_raw, fb_raw],
        mode,
        Path::new(DEFAULT_LOG_DIR),
    )?;
    let home = effective_home_dir(None, pre.target_home(), "/var/lib/vulcan-qa");
    let cfg = QadConfig::load_production(cli.common.config.as_deref(), &home)?;
    let cfg = with_cli_paths(cfg, cli)?;
    let (lane, founder) = listeners(&mut pre, &cfg, mode)?;
    let creds_path = cfg.qa_home.join(USER_CREDENTIALS_REL);
    let credential_env = load_private_credentials(&creds_path, current_euid())?;
    let rt = build_multi_thread_runtime()?;
    rt.block_on(serve(cfg, (lane, founder), credential_env))
}

fn is_same_socket(lane: &Path, founder: &Path) -> Result<bool, QadConfigError> {
    Ok(normalize_socket_path(lane)? == normalize_socket_path(founder)?)
}

fn with_cli_paths(mut cfg: QadConfig, cli: Cli) -> Result<QadConfig, QadConfigError> {
    for (dst, src) in [
        (&mut cfg.lane_socket_path, cli.lane_socket),
        (&mut cfg.founder_socket_path, cli.founder_socket),
        (&mut cfg.broker_socket_path, cli.broker_socket),
        (&mut cfg.diag_socket_path, cli.diag_socket),
        (&mut cfg.state_db_path, cli.state_db),
    ] {
        if let Some(p) = src {
            *dst = p;
        }
    }
    cfg.validate()
}

fn listeners(
    pre: &mut PrebindOutcome,
    cfg: &QadConfig,
    mode: u32,
) -> Result<(BoundUnixSocket, BoundUnixSocket), IpcError> {
    let (lane, founder) = (&cfg.lane_socket_path, &cfg.founder_socket_path);
    match (pre.listener(lane, mode)?, pre.listener(founder, mode)?) {
        (Some(lane), Some(founder)) => Ok((lane, founder)),
        _ => QadServer::bind_sockets(lane.clone(), founder.clone(), mode),
    }
}

async fn serve(
    cfg: QadConfig,
    (lane, founder): (BoundUnixSocket, BoundUnixSocket),
    credential_env: HashMap<String, SecretString>,
) -> Result<(), Box<dyn Error>> {
    let deps = build_dependencies(&cfg, credential_env)?;
    let (lp, fp, bp, dp) = (
        cfg.lane_socket_path.clone(),
        cfg.founder_socket_path.clone(),
        cfg.broker_socket_path.clone(),
        cfg.diag_socket_path.clone(),
    );
    let store = open_state_store(&cfg.state_db_path)?;
    let svc = Arc::new(QadService::new(cfg, store, deps));
    let server = QadServer::from_bound(
        lane,
        founder,
        Arc::clone(&svc),
        Arc::new(OsPeerAuthenticator),
    );
    log_recovery(svc.recover_on_startup().await?);

    tracing::info!(
        lane_socket = %lp.display(), founder_socket = %fp.display(),
        broker_socket = %bp.display(), diag_socket = %dp.display(),
        "foreman-qad listening"
    );

    let (sd_tx, sd_rx) = shutdown_signal_pair();
    let cp_task = svc
        .store()
        .spawn_wal_checkpoint_task(WAL_CHECKPOINT_INTERVAL, sd_rx.clone());
    let prune_task = svc.spawn_observability_pruning(PRUNE_INTERVAL, sd_rx.clone());

    let res = server.serve((sd_tx, sd_rx)).await;
    for task in [cp_task, prune_task] {
        task.abort();
        let _ = task.await;
    }
    let _ = svc.store().shutdown().await;
    res?;
    Ok(())
}

fn open_state_store(path: &Path) -> Result<Store, Box<dyn Error>> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)?;
    }
    Ok(Store::open_with_config(
        path,
        StoreConfig::default().with_schema_profile(SchemaProfile::Qad),
    )?)
}

fn log_recovery(rec: QadStartupRecovery) {
    if rec != QadStartupRecovery::default() {
        tracing::warn!(
            recovered_pr_checks = rec.recovered_pr_checks,
            recovered_qa_runs = rec.recovered_qa_runs,
            interrupted_assessments = rec.interrupted_assessments,
            swept_vision_dirs = rec.swept_vision_dirs,
            "foreman-qad startup recovery completed"
        );
    }
}

fn build_dependencies(
    cfg: &QadConfig,
    credential_env: HashMap<String, SecretString>,
) -> Result<QadDependencies, Box<dyn Error>> {
    let broker = Arc::new(UnixQaBrokerClient::with_options(
        &cfg.broker_socket_path,
        DEFAULT_BROKER_RPC_TIMEOUT,
        cfg.resolve_broker_uid()?,
    ));
    let exec = Arc::new(
        UnixDiagCaptureExecutor::with_options(
            &cfg.diag_socket_path,
            DEFAULT_DIAG_RPC_GRACE,
            DEFAULT_DIAG_MAX_TIMEOUT,
            cfg.resolve_diag_uid()?,
        )
        .with_default_app_origin(cfg.diag_app_origin.clone()),
    );
    let vis = VisionBackend::new(VisionBackendConfig {
        command: cfg.vision_command.clone(),
        qa_home: cfg.qa_home.clone(),
        vision_tmp_dir: Some(cfg.vision_tmp_dir.clone()),
        timeout: Duration::from_secs(cfg.vision_timeout_secs),
        credential_env,
    });

    let gh = Arc::new(
        GitHubClient::builder()
            .api_base_url(cfg.api_base_url.as_str())
            .build()?,
    );
    Ok(QadDependencies {
        broker,
        github: gh,
        executor: exec,
        assessor: QaAssessor::Harness(vis),
        clock: Arc::new(SystemClock),
    })
}

#[cfg(test)]
mod tests {
    use std::fs::{self, DirBuilder, Permissions};
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    use nix::unistd::{Gid, Uid, User};
    use serde_json::json;

    use super::*;

    #[test]
    fn socket_comparison_uses_normalized_paths() {
        for (lane, founder, same) in [
            ("/run/qa/qa.sock", "/run/qa/./qa.sock", true),
            ("/run/qa/qa-lane.sock", "/run/qa/qa-founder.sock", false),
        ] {
            assert_eq!(
                is_same_socket(Path::new(lane), Path::new(founder)).unwrap(),
                same,
                "{lane} {founder}"
            );
        }
    }

    #[test]
    fn nonroot_startup_binds_the_resolved_socket_pair_in_directories_it_owns() {
        foreman_protocol::fs::trust_process_temp_dir().unwrap();
        let Ok(Some(user)) = User::from_uid(Uid::effective()) else {
            return;
        };
        if user.uid.is_root() || user.gid != Gid::effective() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let dir = |name: &str, mode| {
            let path = base.join(name);
            DirBuilder::new().mode(0o700).create(&path).unwrap();
            fs::set_permissions(&path, Permissions::from_mode(mode)).unwrap();
            path
        };
        let (owned, flags, shared) = (dir("cfg", 0o755), dir("cli", 0o755), dir("any", 0o777));
        let start = |configured: [&Path; 2], flags: Option<[&Path; 2]>| {
            let layer = serde_json::from_value(json!({
                "lane_socket_path": configured[0], "founder_socket_path": configured[1],
                "broker_socket_path": base.join("broker.sock"),
                "diag_socket_path": base.join("diag.sock"), "evidence_repo": "acme/evidence",
                "app_identities": {"qa_app_id": 1, "reviewer_app_id": 2, "foreman_app_id": 3}
            }))
            .unwrap();
            let mut args = vec!["foreman-qad"];
            if let Some([lane, founder]) = flags {
                args.extend(["--lane-socket", lane.to_str().unwrap()]);
                args.extend(["--founder-socket", founder.to_str().unwrap()]);
            }
            let cfg = QadConfig::from_layers(layer, None, &base).unwrap();
            let cfg = with_cli_paths(cfg, Cli::try_parse_from(args).unwrap())?;
            let defaults = [base.join("absent/a.sock"), base.join("absent/b.sock")];
            let mut pre =
                prebind_and_drop_privileges(Some(&user.name), &defaults, 0o666, &base.join("log"))?;
            listeners(&mut pre, &cfg, 0o666).map_err(Box::<dyn Error>::from)
        };
        let pair = |dir: &Path| [dir.join("lane.sock"), dir.join("founder.sock")];
        let (owned, flags, shared) = (pair(&owned), pair(&flags), pair(&shared));

        for (flag, expected) in [(None, &owned), (Some(&flags), &flags)] {
            let (lane, founder) = start(
                [&owned[0], &owned[1]],
                flag.map(|pair| [pair[0].as_path(), pair[1].as_path()]),
            )
            .unwrap();
            assert_eq!([lane.path(), founder.path()], [&expected[0], &expected[1]]);
        }
        assert!(start([&owned[0], &shared[1]], None).is_err());
        assert!(!shared[1].exists());
        assert!(start([&owned[0], &owned[1]], Some([&flags[0], &flags[0]])).is_err());
        assert!(!flags[0].exists());
    }
}
