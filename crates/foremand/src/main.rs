//! Standalone `foremand` control plane daemon binary.

use std::fmt::Display;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process;
use std::sync::Arc;

use clap::{Parser, Subcommand};
use foreman_github::GitHubClient;
use foreman_ipc::peer::{SidecarPeerUidError, resolve_configured_sidecar_expected_peer_uid};
use foreman_ipc::{
    build_multi_thread_runtime, init_daemon_tracing, set_private_umask, wait_for_shutdown_signal,
};
use foreman_protocol::SocketEndpoint;
use foremand::workspace_access::CredentialMode;
use foremand::{
    ControlPlaneTokenProvider, DEFAULT_FOREMAND_BIN, DaemonConfig, ForemandBuilder, ForemandDaemon,
    ForemandResult, SystemClock, UnixBrokerClient, render_launchagent_plist_with_config,
};
use secrecy::SecretString;
use tracing::{error, info};

#[derive(Debug, Parser)]
#[command(name = "foremand", version, about = "Foreman v2 control plane daemon")]
struct Args {
    #[command(subcommand)]
    command: Option<DaemonCommand>,
    #[arg(long)]
    config: Option<PathBuf>,
    #[arg(long)]
    socket: Option<PathBuf>,
    #[arg(long)]
    db: Option<PathBuf>,
    #[arg(long)]
    webhook_addr: Option<SocketAddr>,
    #[arg(long)]
    webhook_path: Option<String>,
    #[arg(long)]
    webhook_secret_env: Option<String>,
    #[arg(long)]
    github_token_env: Option<String>,
    #[arg(long)]
    mirrors_root: Option<PathBuf>,
    #[arg(long)]
    bases_root: Option<PathBuf>,
    #[arg(long)]
    workspaces_root: Option<PathBuf>,
    #[arg(long)]
    trash_root: Option<PathBuf>,
    #[arg(long)]
    broker_socket: Option<PathBuf>,
}

impl Args {
    fn has_daemon_flags(&self) -> bool {
        self.config.is_some()
            || self.socket.is_some()
            || self.db.is_some()
            || self.webhook_addr.is_some()
            || self.webhook_path.is_some()
            || self.webhook_secret_env.is_some()
            || self.github_token_env.is_some()
            || self.mirrors_root.is_some()
            || self.bases_root.is_some()
            || self.workspaces_root.is_some()
            || self.trash_root.is_some()
            || self.broker_socket.is_some()
    }
}

#[derive(Debug, Subcommand)]
enum DaemonCommand {
    #[command(hide = true)]
    WorkspaceOp {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    #[command(hide = true)]
    LaneExec {
        #[arg(long, required_unless_present = "cache_dir")]
        home: Option<PathBuf>,
        #[arg(long)]
        cache_dir: Option<PathBuf>,
        #[arg(long = "credential", requires = "home")]
        credentials: Vec<String>,
        #[arg(long = "required-credential", requires = "home")]
        required_credentials: Vec<String>,
        #[arg(long, requires = "home")]
        provider_keys_only: bool,
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// Render a macOS LaunchAgent plist with resolved absolute paths (no literal `~`).
    RenderLaunchagent {
        #[arg(long)]
        home: Option<PathBuf>,
        #[arg(long, default_value = DEFAULT_FOREMAND_BIN)]
        bin: PathBuf,
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long)]
        create_log_dir: bool,
    },
}

fn main() {
    let args = Args::parse();
    if !matches!(args.command, Some(DaemonCommand::LaneExec { .. })) {
        set_private_umask();
    }
    let has_daemon_flags = args.has_daemon_flags();
    match args.command {
        Some(DaemonCommand::LaneExec {
            home,
            cache_dir,
            credentials,
            required_credentials,
            provider_keys_only,
            command,
        }) => command_error(foremand::workspace_access::exec_lane_harness(
            home.as_deref(),
            cache_dir.as_deref(),
            [
                (CredentialMode::Optional, &credentials),
                (CredentialMode::Required, &required_credentials),
            ],
            provider_keys_only,
            &command,
        )),
        Some(DaemonCommand::WorkspaceOp { args }) => workspace_op(&args),
        Some(DaemonCommand::RenderLaunchagent {
            home,
            bin,
            config,
            create_log_dir,
        }) => {
            if has_daemon_flags {
                command_error("daemon flags cannot be combined with render-launchagent");
            }
            render_launchagent(home, bin, config, create_log_dir);
        }
        None => run_daemon(args),
    }
}

fn command_error(err: impl Display) -> ! {
    eprintln!("foremand: {err}");
    process::exit(2);
}

fn workspace_op(args: &[String]) {
    use foremand::ForemandError;
    use foremand::workspace_access::{
        WORKSPACE_OP_ALREADY_EXISTS, WorkspaceOpStatus, run_workspace_op_with_output,
    };

    match run_workspace_op_with_output(args, std::io::stdin().lock(), std::io::stdout().lock()) {
        Ok(WorkspaceOpStatus::Staged) => println!("staged"),
        Ok(WorkspaceOpStatus::Done) => {}
        Ok(WorkspaceOpStatus::Missing) => {
            if args.first().is_some_and(|op| op == "resume") {
                println!("missing");
            }
            process::exit(1);
        }
        Err(err @ ForemandError::WorkspaceEntryExists(_)) => {
            eprintln!("foremand: {err}");
            process::exit(WORKSPACE_OP_ALREADY_EXISTS);
        }
        Err(err) => command_error(err),
    }
}

fn render_launchagent(
    home: Option<PathBuf>,
    bin: PathBuf,
    config: Option<PathBuf>,
    create_log_dir: bool,
) {
    let resolved_home = home
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| command_error("--home is required when HOME is unset"));
    let xml = render_launchagent_plist_with_config(
        &resolved_home,
        &bin,
        config.as_deref(),
        create_log_dir,
    )
    .unwrap_or_else(|err| command_error(err));
    print!("{xml}");
}

fn load_config(args: Args) -> DaemonConfig {
    let mut cfg = match args.config.as_deref() {
        Some(path) => DaemonConfig::from_file(path).unwrap_or_else(|err| {
            error!(error = %err, "failed to load foremand configuration");
            process::exit(2);
        }),
        None => DaemonConfig::default(),
    };
    if let Err(err) = cfg.validate_production_policy() {
        error!(error = %err, "foremand configuration rejected by production policy");
        process::exit(2);
    }
    cfg.socket_path = args.socket.unwrap_or(cfg.socket_path);
    cfg.db_path = args.db.unwrap_or(cfg.db_path);
    cfg.webhook.bind_addr = args.webhook_addr.unwrap_or(cfg.webhook.bind_addr);
    cfg.webhook.path = args.webhook_path.unwrap_or(cfg.webhook.path);
    if let Some(env_name) = args.webhook_secret_env {
        cfg.webhook.secret = Some(secret_from_env(&env_name).unwrap_or_else(|| {
            error!(
                env_var = env_name,
                "explicitly configured --webhook-secret-env is unset or empty"
            );
            process::exit(2);
        }));
    } else if cfg.webhook.secret.is_none() {
        cfg.webhook.secret = secret_from_env("FOREMAN_WEBHOOK_SECRET");
    }
    cfg.mirrors_root = args.mirrors_root.unwrap_or(cfg.mirrors_root);
    cfg.bases_root = args.bases_root.unwrap_or(cfg.bases_root);
    cfg.workspaces_root = args.workspaces_root.unwrap_or(cfg.workspaces_root);
    cfg.trash_root = args.trash_root.unwrap_or(cfg.trash_root);
    cfg.broker_socket_path = args.broker_socket.unwrap_or(cfg.broker_socket_path);
    cfg
}

fn secret_from_env(name: &str) -> Option<SecretString> {
    let raw = std::env::var(name).ok()?;
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| SecretString::from(trimmed.to_owned()))
}

fn run_daemon(mut args: Args) {
    init_daemon_tracing(false);
    let webhook_addr_explicit = args.webhook_addr.is_some();
    let github_token_env = args.github_token_env.take();
    let cfg = load_config(args);
    let token = match github_token_env {
        Some(name) => Some(secret_from_env(&name).unwrap_or_else(|| {
            error!(
                env_var = name,
                "explicitly configured --github-token-env is unset or empty"
            );
            process::exit(2);
        })),
        None => secret_from_env("FOREMAN_GITHUB_TOKEN"),
    };
    let rt = build_multi_thread_runtime().unwrap_or_else(|err| {
        error!(error = %err, "failed to initialize Tokio runtime");
        process::exit(2);
    });
    if rt.block_on(serve(cfg, webhook_addr_explicit, token)) {
        process::exit(2);
    }
}

fn resolve_broker_uid(cfg: &DaemonConfig) -> Result<Option<u32>, SidecarPeerUidError> {
    resolve_configured_sidecar_expected_peer_uid(
        &cfg.broker_socket_path,
        SocketEndpoint::Broker,
        cfg.expected_broker_uid,
    )
}

async fn start_daemon(
    cfg: DaemonConfig,
    webhook_addr_explicit: bool,
    token: Option<SecretString>,
) -> Option<ForemandDaemon> {
    let broker_uid = resolve_broker_uid(&cfg)
        .inspect_err(|err| error!(error = %err, "failed to resolve broker peer UID"))
        .ok()?;
    let broker = Arc::new(UnixBrokerClient::with_expected_uid(
        &cfg.broker_socket_path,
        cfg.rpc_read_timeout,
        broker_uid,
    ));
    let access = foremand::OsWorkspaceAccessPreparer::for_policy(
        cfg.workspace_provision_helper.clone(),
        &cfg.lane_identity,
    );
    let mut builder = ForemandBuilder::new(cfg)
        .with_workspace_access(Arc::new(access))
        .with_broker(broker.clone());
    if webhook_addr_explicit {
        builder = builder.with_webhook_enabled(true);
    }
    if let Some(provider) =
        ControlPlaneTokenProvider::discover(broker, token, Arc::new(SystemClock)).await
    {
        let gh_client = GitHubClient::builder()
            .build()
            .inspect_err(
                |err| error!(error = %err, "failed to initialize GitHubClient for delta sync"),
            )
            .ok()?;
        builder = builder.with_github(Arc::new(gh_client), Arc::new(provider));
    }

    builder
        .start()
        .await
        .inspect_err(|err| error!(error = %err, "failed to start foremand"))
        .ok()
}

async fn serve(
    cfg: DaemonConfig,
    webhook_addr_explicit: bool,
    token: Option<SecretString>,
) -> bool {
    let Some(mut daemon) = start_daemon(cfg, webhook_addr_explicit, token).await else {
        return true;
    };
    info!(
        socket = %daemon.socket_path().display(),
        webhook_addr = ?daemon.webhook_addr(),
        "foremand control plane started"
    );
    if let Some(lifecycle) = daemon.try_lifecycle().cloned() {
        tokio::spawn(async move { lifecycle.grant_lane_code_access().await });
    }

    let server_failed = watch_server(&mut daemon).await;
    daemon
        .shutdown()
        .await
        .inspect_err(|err| error!(error = %err, "foremand shutdown failed"))
        .is_err()
        || server_failed
}

async fn watch_server(daemon: &mut ForemandDaemon) -> bool {
    let failure = tokio::select! {
        _ = wait_for_shutdown_signal() => None,
        res = daemon.wait_fatal_exit() => Some(res),
    };
    let Some(result) = failure else {
        info!("shutdown signal received; draining foremand");
        return false;
    };
    report_server_failure(result);
    true
}

fn report_server_failure(result: ForemandResult<()>) {
    let (error, message) = match &result {
        Ok(()) => (
            None,
            "foremand server exited unexpectedly without shutdown signal",
        ),
        Err(err) => (
            Some(tracing::field::display(err)),
            "foremand server exited unexpectedly",
        ),
    };
    error!(error, "{message}");
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use foreman_ipc::peer::resolve_sidecar_expected_peer_uid;
    use foreman_protocol::BROKER_SOCKET;

    use super::*;

    #[test]
    fn broker_peer_uid_uses_the_effective_socket() {
        let mut cfg = DaemonConfig::default();
        let default_uid = resolve_sidecar_expected_peer_uid(
            Path::new(BROKER_SOCKET),
            SocketEndpoint::Broker,
            None,
        );
        assert_eq!(resolve_broker_uid(&cfg).ok(), default_uid.ok().map(Some));

        cfg.expected_broker_uid = Some(4321);
        assert_eq!(resolve_broker_uid(&cfg).unwrap(), Some(4321));

        let dir = tempfile::TempDir::new().unwrap();
        cfg.expected_broker_uid = None;
        cfg.broker_socket_path = dir.path().join("broker.sock");
        assert_eq!(resolve_broker_uid(&cfg).unwrap(), None);
    }
}
