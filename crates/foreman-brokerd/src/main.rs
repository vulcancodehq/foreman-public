use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use clap::Parser;
use foreman_brokerd::config::{BrokerConfig, default_config_path};
use foreman_brokerd::server::{BrokerServer, BrokerService};
use foreman_ipc::{
    DEFAULT_LOG_DIR, DaemonCommonArgs, LaunchdProcessType, LaunchdSession, LaunchdSpec,
    build_multi_thread_runtime, effective_home_dir, init_daemon_tracing, parse_octal_mode,
    prebind_and_drop_privileges, render_launchd_plist, set_private_umask, shutdown_signal_channel,
    verify_prebound_socket_path,
};
use foreman_protocol::{BROKER_SOCKET, EXIT_OK, EXIT_USAGE_OR_ERROR};

const LAUNCHD_SPEC: LaunchdSpec<'static> = LaunchdSpec {
    label: "com.vulcancodehq.foreman.brokerd",
    program_args: &[
        "/usr/local/bin/foreman-brokerd",
        "--run-as",
        "foreman-broker",
        "--socket",
        "/var/run/foreman/broker.sock",
    ],
    process_type: LaunchdProcessType::Standard,
    session: LaunchdSession::Inherit,
    env: &[],
    stdout_path: "/var/log/foreman/brokerd.log",
    stderr_path: "/var/log/foreman/brokerd.err.log",
};

#[derive(Debug, Parser)]
#[command(
    name = "foreman-brokerd",
    version,
    about = "Foreman v2 credential and capability broker daemon"
)]
struct Cli {
    /// Override the broker Unix domain socket path from brokerd.json.
    #[arg(long)]
    socket: Option<PathBuf>,

    /// Optional broker home directory used to confine private secret files.
    #[arg(long)]
    home: Option<PathBuf>,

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
            tracing::error!(error = %msg, "foreman-brokerd failed");
            ExitCode::from(EXIT_USAGE_OR_ERROR as u8)
        }
    }
}

fn run_sync(cli: Cli) -> Result<(), String> {
    let mode = parse_octal_mode(&cli.common.socket_mode)?;
    let bind_path = cli
        .socket
        .clone()
        .unwrap_or_else(|| PathBuf::from(BROKER_SOCKET));
    let mut pre = prebind_and_drop_privileges(
        cli.common.run_as.as_deref(),
        &[bind_path],
        mode,
        Path::new(DEFAULT_LOG_DIR),
    )
    .map_err(|e| e.to_string())?;
    let prebound = pre.bound.pop();

    let effective_home = effective_home_dir(cli.home, pre.target_home, "/var/lib/foreman-broker");
    let config_path = cli
        .common
        .config
        .unwrap_or_else(|| default_config_path(&effective_home));

    let mut config = BrokerConfig::load_from_file(&config_path, None, Some(&effective_home))
        .map_err(|e| format!("failed to load broker configuration: {e}"))?;
    config.apply_cli_overrides(cli.socket);

    if let Some(ref bound) = prebound {
        verify_prebound_socket_path(&config.socket_path, bound).map_err(|e| e.to_string())?;
    }

    let secrets = config
        .load_secrets(None, Some(&effective_home))
        .map_err(|e| format!("failed to load broker secrets: {e}"))?;

    let rt = build_multi_thread_runtime()
        .map_err(|e| format!("failed to initialize Tokio runtime: {e}"))?;

    rt.block_on(async move {
        let service = Arc::new(
            BrokerService::with_defaults(config, secrets).map_err(|error| error.to_string())?,
        );
        let server = match prebound {
            Some(bound) => BrokerServer::from_bound_os(bound, service)
                .map_err(|e| format!("failed to adopt pre-bound broker socket: {e}"))?,
            None => {
                let path = service.config().socket_path.clone();
                BrokerServer::bind_os(&path, service, mode)
                    .map_err(|e| format!("failed to bind broker socket {}: {e}", path.display()))?
            }
        };

        tracing::info!(socket = %server.socket_path().display(), "foreman-brokerd listening");
        server
            .serve(shutdown_signal_channel())
            .await
            .map_err(|e| e.to_string())
    })
}

#[cfg(test)]
#[test]
fn render_launchd_cli_flag_and_spec_are_valid() {
    let cli = Cli::try_parse_from(["foreman-brokerd", "--render-launchd"]).unwrap();
    assert!(cli.render_launchd);
    assert!(render_launchd_plist(&LAUNCHD_SPEC).contains("<string>Standard</string>"));
}
