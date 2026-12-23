//! Unpublished `foremand` host whose GitHub client can reach only a loopback address.

use std::fmt::Display;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::Arc;

use foreman_e2e::{Flags, LoopbackApi};
use foreman_ipc::peer::resolve_configured_sidecar_expected_peer_uid;
use foreman_ipc::{
    build_multi_thread_runtime, init_daemon_tracing, set_private_umask, wait_for_shutdown_signal,
};
use foreman_protocol::{EXIT_USAGE_OR_ERROR, SocketEndpoint};
use foreman_qad::foreman_github::GitHubClient;
use foremand::workspace_access::{
    WORKSPACE_OP_ALREADY_EXISTS, WorkspaceOpStatus, exec_lane_harness, run_workspace_op_with_output,
};
use foremand::{
    ControlPlaneTokenProvider, DaemonConfig, ForemandBuilder, ForemandDaemon, ForemandError,
    OsWorkspaceAccessPreparer, SidecarEndpoints, SystemClock, UnixBrokerClient,
    render_launchagent_plist_with_config,
};

const NAME: &str = "foreman-e2e-foremand";
const CONFIG: &str = "--config";
const API_BASE: &str = "--github-api-base";

struct DaemonArgs {
    config: PathBuf,
    api: LoopbackApi,
}

impl DaemonArgs {
    fn take(flags: &mut Flags) -> Result<Self, String> {
        Ok(Self {
            config: flags.required(CONFIG)?.into(),
            api: flags
                .required(API_BASE)?
                .parse()
                .map_err(|reason| format!("{API_BASE}: {reason}"))?,
        })
    }
}

fn main() {
    let mut args = std::env::args().skip(1).peekable();
    let command = args.next_if(|argument| !argument.starts_with("--") || argument == "--version");
    if command.as_deref() != Some("lane-exec") {
        set_private_umask();
    }
    let result = match command.as_deref() {
        None => daemon_args(args).and_then(run_daemon),
        Some("--version") => {
            println!("{NAME} {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some("render-launchagent") => render_launchagent(args),
        Some("workspace-op") => {
            workspace_op(&args.collect::<Vec<_>>());
            Ok(())
        }
        Some("lane-exec") => lane_exec(args),
        Some(other) => Err(format!("unknown command {other:?}")),
    };
    if let Err(error) = result {
        refuse(error);
    }
}

fn refuse(error: impl Display) -> ! {
    eprintln!("{NAME}: {error}");
    process::exit(EXIT_USAGE_OR_ERROR);
}

fn daemon_args(args: impl Iterator<Item = String>) -> Result<DaemonArgs, String> {
    DaemonArgs::take(&mut Flags::parse(args, &[CONFIG, API_BASE])?)
}

/// The daemon runs this program again as the lane account, with the arguments of `foremand`.
fn lane_exec(args: impl Iterator<Item = String>) -> Result<(), String> {
    let allowed = ["--home", "--cache-dir", "--credential"];
    let mut flags = Flags::parse(args, &allowed)?;
    let home = flags.optional("--home")?.map(PathBuf::from);
    let cache_dir = flags.optional("--cache-dir")?.map(PathBuf::from);
    let credentials = flags.all("--credential");
    Err(exec_lane_harness(
        home.as_deref(),
        cache_dir.as_deref(),
        &credentials,
        &flags.into_trailing(),
    )
    .to_string())
}

/// Takes the flags of `foremand render-launchagent`. `--create-log-dir` is the only switch.
fn render_launchagent(args: impl Iterator<Item = String>) -> Result<(), String> {
    let (switches, args): (Vec<_>, Vec<_>) = args.partition(|flag| flag == "--create-log-dir");
    let mut flags = Flags::parse(args, &["--home", "--bin", CONFIG, API_BASE])?;
    let daemon = DaemonArgs::take(&mut flags)?;
    let rendered = render_launchagent_plist_with_config(
        Path::new(&flags.required("--home")?),
        Path::new(&flags.required("--bin")?),
        Some(&daemon.config),
        !switches.is_empty(),
    )
    .map_err(|error| error.to_string())?;
    print!("{}", with_api_base(&rendered, daemon.api));
    Ok(())
}

/// `ProgramArguments` is the only array of the rendered property list.
fn with_api_base(plist: &str, api: LoopbackApi) -> String {
    let end = "    </array>";
    let arguments =
        format!("        <string>{API_BASE}</string>\n        <string>{api}</string>\n{end}");
    plist.replacen(end, &arguments, 1)
}

fn workspace_op(args: &[String]) {
    match run_workspace_op_with_output(args, std::io::stdin().lock(), std::io::stdout().lock()) {
        Ok(WorkspaceOpStatus::Staged) => println!("staged"),
        Ok(WorkspaceOpStatus::Done) => {}
        Ok(WorkspaceOpStatus::Missing) => {
            println!("missing");
            process::exit(1);
        }
        Err(error @ ForemandError::WorkspaceEntryExists(_)) => {
            eprintln!("{NAME}: {error}");
            process::exit(WORKSPACE_OP_ALREADY_EXISTS);
        }
        Err(error) => refuse(error),
    }
}

fn run_daemon(args: DaemonArgs) -> Result<(), String> {
    init_daemon_tracing(false);
    build_multi_thread_runtime()
        .map_err(|error| error.to_string())?
        .block_on(serve(args))
        .map_err(|error| error.to_string())
}

/// Finds every sidecar beside the configured broker, so a host that runs outside
/// `/var/run/foreman` cannot reach an installed Foreman.
fn sidecars_beside(broker: &Path) -> Option<SidecarEndpoints> {
    let run_dir = broker.parent()?.parent()?;
    Some(SidecarEndpoints {
        broker: broker.to_owned(),
        relay: run_dir.join("relay/relay.sock"),
        reviewer: run_dir.join("reviewer/reviewer.sock"),
        qa_lane: run_dir.join("qa/qa-lane.sock"),
        qa_founder: run_dir.join("qa/qa-founder.sock"),
        diag: run_dir.join("diag/diag.sock"),
    })
}

async fn start(args: DaemonArgs) -> Result<ForemandDaemon, ForemandError> {
    let config = DaemonConfig::from_file(&args.config)?;
    config.validate_production_policy()?;
    let invalid = |reason: String| ForemandError::InvalidConfig { reason };
    let broker_uid = resolve_configured_sidecar_expected_peer_uid(
        &config.broker_socket_path,
        SocketEndpoint::Broker,
        config.expected_broker_uid,
    )
    .map_err(|error| invalid(error.to_string()))?;
    let broker = Arc::new(UnixBrokerClient::with_expected_uid(
        &config.broker_socket_path,
        config.rpc_read_timeout,
        broker_uid,
    ));
    let sidecars = sidecars_beside(&config.broker_socket_path)
        .ok_or_else(|| invalid("the broker socket needs a runtime directory".to_owned()))?;
    let access = OsWorkspaceAccessPreparer::for_policy(
        config.workspace_provision_helper.clone(),
        &config.lane_identity,
    );
    let tokens = ControlPlaneTokenProvider::discover(broker.clone(), None, Arc::new(SystemClock))
        .await
        .ok_or_else(|| invalid("the broker has no control-plane App".to_owned()))?;
    let github = GitHubClient::builder()
        .api_base_url(args.api.to_string())
        .build()?;
    ForemandBuilder::new(config)
        .with_workspace_access(Arc::new(access))
        .with_broker(broker)
        .with_sidecar_endpoints(sidecars)
        .with_github(Arc::new(github), Arc::new(tokens))
        .start()
        .await
}

async fn serve(args: DaemonArgs) -> Result<(), ForemandError> {
    let mut daemon = start(args).await?;
    eprintln!("{NAME}: listening on {}", daemon.socket_path().display());
    if let Some(lifecycle) = daemon.try_lifecycle().cloned() {
        tokio::spawn(async move { lifecycle.grant_lane_code_access().await });
    }
    let ended = tokio::select! {
        _ = wait_for_shutdown_signal() => Ok(()),
        result = daemon.wait_fatal_exit() => Err(unexpected_exit(result)),
    };
    daemon.shutdown().await.and(ended)
}

/// Only a shutdown signal may end the server, so a clean exit without one is a failure too.
fn unexpected_exit(result: Result<(), ForemandError>) -> ForemandError {
    result.err().unwrap_or_else(|| {
        std::io::Error::other("the server exited without a shutdown signal").into()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_server_exit_without_a_shutdown_signal_is_a_failure() {
        let failure = ForemandError::Conflict("bound".to_owned());
        assert_eq!(unexpected_exit(Err(failure)).to_string(), "conflict: bound");
        assert!(matches!(unexpected_exit(Ok(())), ForemandError::Io(_)));
    }

    #[test]
    fn the_launch_agent_passes_the_api_base_after_the_configuration() {
        let home = tempfile::TempDir::new().unwrap();
        let plist = render_launchagent_plist_with_config(
            home.path(),
            Path::new("/opt/e2e/foremand"),
            Some(Path::new("/opt/e2e/foremand.yaml")),
            false,
        )
        .unwrap();
        let api = "http://127.0.0.1:50001".parse().unwrap();
        let rendered = with_api_base(&plist, api);
        let arguments: Vec<_> = rendered
            .split_once("<array>")
            .and_then(|(_, rest)| rest.split_once("</array>"))
            .unwrap()
            .0
            .lines()
            .filter_map(|line| {
                line.trim()
                    .strip_prefix("<string>")?
                    .strip_suffix("</string>")
            })
            .collect();
        assert_eq!(
            arguments,
            [
                "/opt/e2e/foremand",
                "--config",
                "/opt/e2e/foremand.yaml",
                API_BASE,
                "http://127.0.0.1:50001",
            ]
        );
    }
}
