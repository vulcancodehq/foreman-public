use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use foreman_ipc::{
    DEFAULT_LAUNCHD_PATH, DEFAULT_LOG_DIR, DaemonCommonArgs, LaunchdProcessType, LaunchdSession,
    LaunchdSpec, SIDECAR_THROTTLE_SECS, bind_unix_socket, build_multi_thread_runtime,
    effective_home_dir, init_daemon_tracing, parse_octal_mode, prebind_and_drop_privileges,
    render_launchd_plist, set_private_umask, shutdown_signal_pair,
};
use foreman_protocol::{EXIT_OK, EXIT_USAGE_OR_ERROR, REVIEWER_SOCKET};
use foreman_reviewerd::backend::OsReviewBackend;
use foreman_reviewerd::broker::{DEFAULT_BROKER_RPC_TIMEOUT, UnixReviewerBrokerClient};
use foreman_reviewerd::config::ReviewerConfig;
use foreman_reviewerd::service::{ReviewerServer, ReviewerService};

const WAL_CHECKPOINT_INTERVAL: Duration = Duration::from_secs(60);
const PRUNE_INTERVAL: Duration = Duration::from_secs(60);

const LAUNCHD_SPEC: LaunchdSpec<'static> = LaunchdSpec {
    label: "com.vulcancodehq.foreman.reviewerd",
    user_name: Some("foreman-reviewer"),
    throttle_interval: Some(SIDECAR_THROTTLE_SECS),
    program_args: &[
        "/usr/local/bin/foreman-reviewerd",
        "--config",
        "/etc/pair/reviewerd.json",
        "--run-as",
        "foreman-reviewer",
        "--socket",
        "/var/run/foreman/reviewer/reviewer.sock",
        "--broker-socket",
        "/var/run/foreman/broker/broker.sock",
    ],
    process_type: LaunchdProcessType::Standard,
    session: LaunchdSession::Inherit,
    env: &[("PATH", DEFAULT_LAUNCHD_PATH)],
    stdout_path: "/var/log/foreman/reviewerd/reviewerd.log",
    stderr_path: "/var/log/foreman/reviewerd/reviewerd.err.log",
};

#[derive(Debug, Parser)]
#[command(
    name = "foreman-reviewerd",
    version,
    about = "Foreman v2 isolated Pair reviewer daemon"
)]
struct Cli {
    #[arg(long)]
    socket: Option<PathBuf>,
    #[arg(long)]
    broker_socket: Option<PathBuf>,
    #[arg(long)]
    state_dir: Option<PathBuf>,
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
        Err(msg) => {
            tracing::error!(error = %msg, "foreman-reviewerd failed");
            ExitCode::from(EXIT_USAGE_OR_ERROR as u8)
        }
    }
}

fn run_sync(cli: Cli) -> Result<(), String> {
    let mode = parse_octal_mode(&cli.common.socket_mode)?;
    let bind_path = cli
        .socket
        .clone()
        .unwrap_or_else(|| PathBuf::from(REVIEWER_SOCKET));
    let mut pre = prebind_and_drop_privileges(
        cli.common.run_as.as_deref(),
        &[bind_path],
        mode,
        Path::new(DEFAULT_LOG_DIR),
    )
    .map_err(|e| e.to_string())?;

    let effective_home = effective_home_dir(None, pre.target_home(), "/var/lib/foreman-reviewer");
    let mut config = ReviewerConfig::load_production(cli.common.config.as_deref(), &effective_home)
        .map_err(|e| e.to_string())?;
    config.apply_cli_overrides(cli.socket, cli.broker_socket, cli.state_dir);
    let broker_uid = config.resolve_broker_uid().map_err(|e| e.to_string())?;

    let listener = pre
        .listener(&config.socket_path, mode)
        .map_err(|e| e.to_string())?;
    let bound = match listener {
        Some(bound) => bound,
        None => bind_unix_socket(&config.socket_path, mode, None, Some(0o755))
            .map_err(|error| error.to_string())?,
    };
    let rt = build_multi_thread_runtime()
        .map_err(|e| format!("failed to initialize Tokio runtime: {e}"))?;

    rt.block_on(async move {
        let broker = Arc::new(UnixReviewerBrokerClient::with_options(
            &config.broker_socket_path,
            DEFAULT_BROKER_RPC_TIMEOUT,
            broker_uid,
        ));
        let backend = Arc::new(OsReviewBackend::default());
        let sock_display = config.socket_path.clone();
        let broker_display = config.broker_socket_path.clone();

        let svc = Arc::new(
            ReviewerService::with_system_defaults(config, broker, backend)
                .map_err(|e| e.to_string())?,
        );
        let server = ReviewerServer::from_bound_os(bound, Arc::clone(&svc))
            .map_err(|error| error.to_string())?;
        let recovered = svc
            .recover_orphaned_jobs()
            .await
            .map_err(|e| e.to_string())?;
        if recovered > 0 {
            tracing::warn!(recovered, "recovered orphaned reviewer jobs from prior run");
        }

        tracing::info!(
            socket = %sock_display.display(),
            broker_socket = %broker_display.display(),
            "foreman-reviewerd listening"
        );

        let (shutdown_tx, shutdown_rx) = shutdown_signal_pair();
        let checkpoint_task = svc
            .store()
            .spawn_wal_checkpoint_task(WAL_CHECKPOINT_INTERVAL, shutdown_rx.clone());
        let prune_task = svc.spawn_observability_pruning(PRUNE_INTERVAL, shutdown_rx.clone());

        svc.resume_pending_replies().await;
        let serve_res = server
            .serve((shutdown_tx, shutdown_rx))
            .await
            .map_err(|e| e.to_string());
        for task in [checkpoint_task, prune_task] {
            task.abort();
            let _ = task.await;
        }
        svc.shutdown().await;
        serve_res
    })
}
