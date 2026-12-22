use std::collections::HashMap;
use std::error::Error;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use foreman_github::GitHubClient;
use foreman_ipc::{
    BoundUnixSocket, DEFAULT_LAUNCHD_PATH, DEFAULT_LOG_DIR, DaemonCommonArgs, LaunchdProcessType,
    LaunchdSession, LaunchdSpec, build_multi_thread_runtime, current_euid, effective_home_dir,
    init_daemon_tracing, parse_octal_mode, prebind_and_drop_privileges, render_launchd_plist,
    set_private_umask, shutdown_signal_channel, verify_prebound_socket_path,
};
use foreman_protocol::{EXIT_OK, EXIT_USAGE_OR_ERROR, QA_FOUNDER_SOCKET, QA_LANE_SOCKET};
use foreman_qad::broker::{DEFAULT_BROKER_RPC_TIMEOUT, UnixQaBrokerClient};
use foreman_qad::config::{
    QadConfig, USER_CREDENTIALS_REL, load_private_credentials, normalize_socket_path,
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

const LAUNCHD_SPEC: LaunchdSpec<'static> = LaunchdSpec {
    label: "com.vulcancodehq.foreman.qad",
    program_args: &[
        "/usr/local/bin/foreman-qad",
        "--run-as",
        "vulcan-qa",
        "--config",
        "/etc/pair/qad.json",
        "--lane-socket",
        "/var/run/foreman/qa-lane.sock",
        "--founder-socket",
        "/var/run/foreman/qa-founder.sock",
        "--broker-socket",
        "/var/run/foreman/broker.sock",
        "--diag-socket",
        "/var/run/foreman/diag.sock",
    ],
    process_type: LaunchdProcessType::Standard,
    session: LaunchdSession::Inherit,
    env: &[("PATH", DEFAULT_LAUNCHD_PATH)],
    stdout_path: "/var/log/foreman/qad.log",
    stderr_path: "/var/log/foreman/qad.err.log",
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
    if cli.common.run_as.is_some()
        && current_euid() == 0
        && normalize_socket_path(&lb_raw)? == normalize_socket_path(&fb_raw)?
    {
        return Err("--lane-socket and --founder-socket must be distinct".into());
    }

    let pre = prebind_and_drop_privileges(
        cli.common.run_as.as_deref(),
        &[lb_raw.clone(), fb_raw.clone()],
        mode,
        Path::new(DEFAULT_LOG_DIR),
    )?;
    let sockets: Result<[BoundUnixSocket; 2], _> = pre.bound.try_into();
    let prebound = match sockets {
        Ok([lane, founder]) => Some((lane, founder)),
        Err(sockets) if sockets.is_empty() => None,
        Err(_) => return Err("expected two pre-bound QA sockets".into()),
    };

    let home = effective_home_dir(None, pre.target_home, "/var/lib/vulcan-qa");
    let mut cfg = QadConfig::load_production(cli.common.config.as_deref(), &home)?;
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
    let cfg = cfg.validate()?;

    if let Some((ref lane_bound, ref founder_bound)) = prebound {
        verify_prebound_socket_path(&cfg.lane_socket_path, lane_bound)?;
        verify_prebound_socket_path(&cfg.founder_socket_path, founder_bound)?;
    }

    let (lane, founder) = match prebound {
        Some(bound) => bound,
        None => QadServer::bind_sockets(
            cfg.lane_socket_path.clone(),
            cfg.founder_socket_path.clone(),
            mode,
        )?,
    };
    let creds_path = cfg.qa_home.join(USER_CREDENTIALS_REL);
    let credential_env = load_private_credentials(&creds_path, current_euid())?;
    let rt = build_multi_thread_runtime()?;
    rt.block_on(serve(cfg, (lane, founder), credential_env))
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

    let sd_rx = shutdown_signal_channel();
    let cp_task = svc
        .store()
        .spawn_wal_checkpoint_task(WAL_CHECKPOINT_INTERVAL, sd_rx.clone());

    let res = server.serve(sd_rx).await;
    cp_task.abort();
    let _ = cp_task.await;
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
    if rec.recovered_pr_checks > 0 || rec.recovered_qa_runs > 0 || rec.swept_vision_dirs > 0 {
        tracing::warn!(
            recovered_pr_checks = rec.recovered_pr_checks,
            recovered_qa_runs = rec.recovered_qa_runs,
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
