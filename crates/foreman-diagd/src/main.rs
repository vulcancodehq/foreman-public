use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use clap::Parser;
use foreman_diagd::browser::OsPlaywrightShimDriver;
use foreman_diagd::config::{DEFAULT_STATE_ROOT, DiagConfig};
use foreman_diagd::peer::OsPeerAuthenticator;
use foreman_diagd::service::{DiagServer, DiagService};
use foreman_ipc::{
    DEFAULT_LAUNCHD_PATH, DEFAULT_LOG_DIR, DaemonCommonArgs, LaunchdProcessType, LaunchdSession,
    LaunchdSpec, SIDECAR_THROTTLE_SECS, build_multi_thread_runtime, effective_home_dir,
    init_daemon_tracing, parse_octal_mode, prebind_and_drop_privileges, render_launchd_plist,
    set_private_umask, shutdown_signal_channel,
};
use foreman_protocol::{DIAG_SOCKET, EXIT_OK, EXIT_USAGE_OR_ERROR};

const LAUNCHD_SPEC: LaunchdSpec<'static> = LaunchdSpec {
    label: "com.vulcancodehq.foreman.diagd",
    user_name: Some("foreman-diagnostic"),
    throttle_interval: Some(SIDECAR_THROTTLE_SECS),
    program_args: &[
        "/usr/local/bin/foreman-diagd",
        "--run-as",
        "foreman-diagnostic",
        "--socket",
        "/var/run/foreman/diag/diag.sock",
    ],
    process_type: LaunchdProcessType::Standard,
    session: LaunchdSession::Create,
    env: &[("PATH", DEFAULT_LAUNCHD_PATH)],
    stdout_path: "/var/log/foreman/diagd/diagd.log",
    stderr_path: "/var/log/foreman/diagd/diagd.err.log",
};

#[derive(Debug, Parser)]
#[command(
    name = "foreman-diagd",
    version,
    about = "Foreman v2 diagnostic daemon"
)]
struct Cli {
    #[arg(long)]
    socket: Option<PathBuf>,
    #[arg(long)]
    playwright_path: Option<PathBuf>,
    #[command(flatten)]
    common: DaemonCommonArgs,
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
            tracing::error!(error = %msg, "foreman-diagd failed");
            ExitCode::from(EXIT_USAGE_OR_ERROR as u8)
        }
    }
}

fn run_sync(cli: Cli) -> Result<(), Box<dyn std::error::Error>> {
    let mode = parse_octal_mode(&cli.common.socket_mode)?;
    let bind_path = cli
        .socket
        .clone()
        .unwrap_or_else(|| PathBuf::from(DIAG_SOCKET));
    let mut pre = prebind_and_drop_privileges(
        cli.common.run_as.as_deref(),
        &[bind_path],
        mode,
        Path::new(DEFAULT_LOG_DIR),
    )?;

    let home = effective_home_dir(None, pre.target_home(), DEFAULT_STATE_ROOT);
    let mut cfg = DiagConfig::load_production(cli.common.config.as_deref(), &home)?;
    if let Some(s) = cli.socket {
        cfg.socket_path = s;
    }
    if let Some(path) = cli.playwright_path {
        cfg.playwright_package_path = Some(path);
        cfg = cfg.validate()?;
    }
    let sock = cfg.socket_path.clone();
    let listener = pre.listener(&sock, mode)?;

    let rt = build_multi_thread_runtime()?;
    rt.block_on(async move {
        let driver = Arc::new(OsPlaywrightShimDriver::from_config(&cfg));
        let svc = Arc::new(DiagService::with_system_defaults(cfg, driver)?);
        let auth = Arc::new(OsPeerAuthenticator);
        let server = match listener {
            Some(bound) => DiagServer::from_bound(bound, svc, auth)?,
            None => DiagServer::bind(&sock, svc, auth, mode)?,
        };
        let (ws_swept, tmp_swept) = server.sweep_orphaned_dirs().await;
        if ws_swept > 0 || tmp_swept > 0 {
            tracing::warn!(
                ws_swept,
                tmp_swept,
                "swept orphaned diagd workspace/temp directories on startup"
            );
        }
        tracing::info!(socket = %sock.display(), "foreman-diagd listening");
        server.serve(shutdown_signal_channel()).await?;
        Ok(())
    })
}

#[cfg(test)]
#[test]
fn render_launchd_cli_flag_creates_session() {
    let cli = Cli::try_parse_from(["foreman-diagd", "--render-launchd"]).unwrap();
    assert!(cli.render_launchd);
    assert!(render_launchd_plist(&LAUNCHD_SPEC).contains("<key>SessionCreate</key>\n    <true/>"));
}
