use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use clap::Parser;
use foreman_ipc::{
    DEFAULT_LOG_DIR, DaemonCommonArgs, LaunchdProcessType, LaunchdSession, LaunchdSpec,
    SIDECAR_THROTTLE_SECS, build_multi_thread_runtime, effective_home_dir, init_daemon_tracing,
    parse_octal_mode, prebind_and_drop_privileges, render_launchd_plist, set_private_umask,
    shutdown_signal_channel,
};
use foreman_protocol::{EXIT_OK, EXIT_USAGE_OR_ERROR, RELAY_SOCKET};
use foreman_relayd::broker_client::{DEFAULT_BROKER_RPC_TIMEOUT, UnixBrokerClient};
use foreman_relayd::config::{RelayConfig, RelayFileConfig, default_config_path};
use foreman_relayd::server::{RelayServer, RelayService};

const LAUNCHD_SPEC: LaunchdSpec<'static> = LaunchdSpec {
    label: "com.vulcancodehq.foreman.relayd",
    user_name: Some("foreman-relay"),
    throttle_interval: Some(SIDECAR_THROTTLE_SECS),
    program_args: &[
        "/usr/local/bin/foreman-relayd",
        "--run-as",
        "foreman-relay",
        "--socket",
        "/var/run/foreman/relay/relay.sock",
        "--broker-socket",
        "/var/run/foreman/broker/broker.sock",
    ],
    process_type: LaunchdProcessType::Standard,
    session: LaunchdSession::Inherit,
    env: &[],
    stdout_path: "/var/log/foreman/relayd/relayd.log",
    stderr_path: "/var/log/foreman/relayd/relayd.err.log",
};

#[derive(Debug, Parser)]
#[command(
    name = "foreman-relayd",
    version,
    about = "Foreman v2 capability-enforced GitHub relay daemon"
)]
struct Cli {
    /// Override the relay Unix domain socket path from relayd.json.
    #[arg(long)]
    socket: Option<PathBuf>,

    /// Override the broker Unix domain socket path from relayd.json.
    #[arg(long)]
    broker_socket: Option<PathBuf>,

    /// Refuse every lane request that merges a pull request or arms auto-merge, even if
    /// relayd.json does not set `pr_only`.
    #[arg(long)]
    pr_only: bool,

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
            tracing::error!(error = %msg, "foreman-relayd failed");
            ExitCode::from(EXIT_USAGE_OR_ERROR as u8)
        }
    }
}

fn run_sync(cli: Cli) -> Result<(), String> {
    let mode = parse_octal_mode(&cli.common.socket_mode)?;
    let bind_path = cli
        .socket
        .clone()
        .unwrap_or_else(|| PathBuf::from(RELAY_SOCKET));
    let mut pre = prebind_and_drop_privileges(
        cli.common.run_as.as_deref(),
        &[bind_path],
        mode,
        Path::new(DEFAULT_LOG_DIR),
    )
    .map_err(|e| e.to_string())?;

    let effective_home = effective_home_dir(None, pre.target_home(), "/var/lib/foreman-relay");
    let config_path = cli
        .common
        .config
        .unwrap_or_else(|| default_config_path(&effective_home));

    let file = RelayFileConfig::load(&config_path, None)
        .map_err(|e| format!("failed to load relay configuration: {e}"))?;
    let pr_only = cli.pr_only || file.pr_only;
    let mut config = RelayConfig::from_file_config(file)
        .map_err(|e| format!("failed to load relay configuration: {e}"))?;
    config.apply_cli_overrides(cli.socket, cli.broker_socket);
    let broker_uid = config.resolve_broker_uid().map_err(|e| e.to_string())?;

    let listener = pre
        .listener(&config.socket_path, mode)
        .map_err(|e| e.to_string())?;

    let rt = build_multi_thread_runtime()
        .map_err(|e| format!("failed to initialize Tokio runtime: {e}"))?;

    rt.block_on(async move {
        let broker_socket_path = config.broker_socket_path.clone();
        let broker_client = Arc::new(UnixBrokerClient::with_options(
            &broker_socket_path,
            DEFAULT_BROKER_RPC_TIMEOUT,
            broker_uid,
        ));

        let service = Arc::new(
            RelayService::with_system_clock(config, None, broker_client)
                .map_err(|e| format!("failed to initialize relay service: {e}"))?
                .with_pr_only(pr_only),
        );
        service.sync_from_broker().await.map_err(|e| {
            format!("failed to sync initial capability secret from foreman-brokerd: {e}")
        })?;

        let server = match listener {
            Some(bound) => RelayServer::from_bound_os(bound, service)
                .map_err(|e| format!("failed to adopt pre-bound relay socket: {e}"))?,
            None => {
                let path = service.config().socket_path.clone();
                RelayServer::bind_os(&path, service, mode)
                    .map_err(|e| format!("failed to bind relay socket {}: {e}", path.display()))?
            }
        };

        tracing::info!(
            socket = %server.socket_path().display(),
            broker_socket = %broker_socket_path.display(),
            pr_only,
            "foreman-relayd listening"
        );
        server
            .serve(shutdown_signal_channel())
            .await
            .map_err(|e| e.to_string())
    })
}

#[cfg(test)]
#[test]
fn render_launchd_cli_flag_and_spec_are_valid() {
    let cli = Cli::try_parse_from(["foreman-relayd", "--render-launchd"]).unwrap();
    assert!(cli.render_launchd);
    assert!(render_launchd_plist(&LAUNCHD_SPEC).contains("<string>Standard</string>"));
}
