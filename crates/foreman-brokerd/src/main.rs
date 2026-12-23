use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use clap::Parser;
use foreman_brokerd::config::{BrokerConfig, BrokerConfigError, default_config_path};
use foreman_brokerd::server::{BrokerServer, BrokerService};
use foreman_ipc::{
    BoundUnixSocket, DEFAULT_LOG_DIR, DaemonCommonArgs, LaunchdProcessType, LaunchdSession,
    LaunchdSpec, SIDECAR_THROTTLE_SECS, build_multi_thread_runtime, effective_home_dir,
    init_daemon_tracing, parse_octal_mode, prebind_and_drop_privileges, render_launchd_plist,
    set_private_umask, shutdown_signal_channel,
};
use foreman_protocol::{BROKER_SOCKET, EXIT_OK, EXIT_USAGE_OR_ERROR};

const LAUNCHD_SPEC: LaunchdSpec<'static> = LaunchdSpec {
    label: "com.vulcancodehq.foreman.brokerd",
    user_name: Some("foreman-broker"),
    throttle_interval: Some(SIDECAR_THROTTLE_SECS),
    program_args: &[
        "/usr/local/bin/foreman-brokerd",
        "--run-as",
        "foreman-broker",
        "--socket",
        "/var/run/foreman/broker/broker.sock",
    ],
    process_type: LaunchdProcessType::Standard,
    session: LaunchdSession::Inherit,
    env: &[],
    stdout_path: "/var/log/foreman/brokerd/brokerd.log",
    stderr_path: "/var/log/foreman/brokerd/brokerd.err.log",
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

struct Startup {
    home: PathBuf,
    config: BrokerConfig,
    listener: Option<BoundUnixSocket>,
}

fn load_config(path: &Path, home: &Path) -> Result<BrokerConfig, BrokerConfigError> {
    BrokerConfig::load_from_file(path, None, Some(home))
}

fn start(
    cli: Cli,
    mode: u32,
    load: impl FnOnce(&Path, &Path) -> Result<BrokerConfig, BrokerConfigError>,
) -> Result<Startup, String> {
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

    let home = effective_home_dir(cli.home, pre.target_home(), "/var/lib/foreman-broker");
    let config_path = cli
        .common
        .config
        .unwrap_or_else(|| default_config_path(&home));

    let mut config = load(&config_path, &home)
        .map_err(|e| format!("failed to load broker configuration: {e}"))?;
    config.apply_cli_overrides(cli.socket);

    let listener = pre
        .listener(&config.socket_path, mode)
        .map_err(|e| e.to_string())?;
    Ok(Startup {
        home,
        config,
        listener,
    })
}

fn run_sync(cli: Cli) -> Result<(), String> {
    let mode = parse_octal_mode(&cli.common.socket_mode)?;
    let Startup {
        home,
        config,
        listener,
    } = start(cli, mode, load_config)?;

    let secrets = config
        .load_secrets(None, Some(&home))
        .map_err(|e| format!("failed to load broker secrets: {e}"))?;

    let rt = build_multi_thread_runtime()
        .map_err(|e| format!("failed to initialize Tokio runtime: {e}"))?;

    rt.block_on(async move {
        let service = Arc::new(
            BrokerService::with_defaults(config, secrets).map_err(|error| error.to_string())?,
        );
        let server = match listener {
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
mod tests {
    use std::fs::{self, DirBuilder, Permissions};
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    use foreman_brokerd::test_support::test_config;
    use foreman_ipc::UidRoleMap;
    use nix::unistd::{Gid, Uid, User};

    use super::*;

    #[test]
    fn render_launchd_cli_flag_and_spec_are_valid() {
        let cli = Cli::try_parse_from(["foreman-brokerd", "--render-launchd"]).unwrap();
        assert!(cli.render_launchd);
        assert!(render_launchd_plist(&LAUNCHD_SPEC).contains("<string>Standard</string>"));
    }

    #[test]
    fn nonroot_startup_binds_the_configured_socket_unless_a_flag_overrides_it() {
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
        let configured = dir("cfg", 0o755).join("broker.sock");
        let overridden = dir("cli", 0o755).join("broker.sock");
        let shared = dir("any", 0o777).join("broker.sock");
        let launch = |configured: &Path, flag: Option<&Path>| {
            let mut args = vec!["foreman-brokerd", "--run-as", &user.name];
            args.extend(["--home", base.to_str().unwrap()]);
            args.extend(
                flag.iter()
                    .flat_map(|path| ["--socket", path.to_str().unwrap()]),
            );
            let load = |_: &Path, _: &Path| {
                test_config(configured.to_owned(), "acme/app", None, UidRoleMap::new())
            };
            start(Cli::try_parse_from(args).unwrap(), 0o666, load)
        };

        for (flag, expected) in [
            (None, &configured),
            (Some(overridden.as_path()), &overridden),
        ] {
            let started = launch(&configured, flag).unwrap();
            assert_eq!(started.listener.unwrap().path(), expected);
        }
        assert!(launch(&shared, None).is_err());
        assert!(!shared.exists());
    }
}
