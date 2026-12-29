use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use clap::{Parser, Subcommand};
use foreman_coordinatord::config::CoordinatorConfig;
use foreman_coordinatord::control::{self, ControlOp, InspectParams};
use foreman_coordinatord::engine::{Dependencies, Engine, stop_offline};
use foreman_coordinatord::judge::SudoJudge;
use foreman_coordinatord::notify::TelegramSender;
use foreman_coordinatord::scope::GoalPolicy;
use foreman_coordinatord::{CoordError, CoordResult};
use foreman_ipc::{
    SystemClock, build_multi_thread_runtime, current_euid, ensure_private_dir_tree,
    init_daemon_tracing, set_private_umask, shutdown_signal_pair,
};
use foreman_protocol::{EXIT_FINDINGS, EXIT_OK, EXIT_USAGE_OR_ERROR};
use serde_json::{Value, json};
use tracing_subscriber::EnvFilter;

/// Unattended supervisor for one repository. It never merges a pull request.
#[derive(Debug, Parser)]
#[command(name = "foreman-coordinatord", version)]
struct Cli {
    /// Path of `coordinatord.yml`.
    #[arg(long, value_name = "FILE")]
    config: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run the supervisor in the foreground.
    Run,
    /// Print the health of the running supervisor as JSON.
    Status,
    /// Print why work of the running supervisor ended or waits, as JSON.
    Inspect {
        /// Report only on this issue.
        #[arg(long)]
        issue: Option<u64>,
    },
    /// Start nothing new, and let the active pull request finish.
    Drain,
    /// Start new work again after a drain.
    Undrain,
    /// Stop every lane, judge and review, and block the next start.
    EmergencyStop,
    /// Allow the next start after an emergency stop.
    ResetEmergencyStop {
        /// Confirm that you resolved every failure in the interlock file.
        #[arg(long)]
        reconciled: bool,
    },
}

fn init_cli_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();
}

fn main() -> ExitCode {
    set_private_umask();
    let cli = Cli::parse();
    let is_daemon = matches!(cli.command, Command::Run);
    if is_daemon {
        init_daemon_tracing(true);
    } else {
        init_cli_tracing();
    }
    let result = build_multi_thread_runtime()
        .map_err(CoordError::from)
        .and_then(|runtime| runtime.block_on(Box::pin(execute(cli))));
    match result {
        Ok(Some(output)) => {
            println!("{output:#}");
            let has_failures = output["failures"]
                .as_array()
                .is_some_and(|failures| !failures.is_empty());
            ExitCode::from(if has_failures { EXIT_FINDINGS } else { EXIT_OK } as u8)
        }
        Ok(None) => ExitCode::from(EXIT_OK as u8),
        Err(error) => {
            if is_daemon {
                tracing::error!(%error, "foreman-coordinatord failed");
            } else {
                eprintln!("{error}");
            }
            ExitCode::from(EXIT_USAGE_OR_ERROR as u8)
        }
    }
}

async fn execute(cli: Cli) -> CoordResult<Option<Value>> {
    let config = CoordinatorConfig::load(&cli.config)?;
    let socket = config.control_socket();
    let op = match cli.command {
        Command::Run => return Box::pin(run(config)).await.map(|()| None),
        Command::ResetEmergencyStop { reconciled } => {
            return reset_emergency_stop(&config, reconciled).await.map(Some);
        }
        Command::EmergencyStop => return Box::pin(emergency_stop(config)).await.map(Some),
        Command::Inspect { issue } => {
            let params = json!(InspectParams { issue });
            let report = control::call_with_params(&socket, ControlOp::Inspect, params);
            return report.await.map(Some);
        }
        Command::Status => ControlOp::Status,
        Command::Drain => ControlOp::Drain,
        Command::Undrain => ControlOp::Undrain,
    };
    control::call(&socket, op).await.map(Some)
}

fn judge(config: &CoordinatorConfig) -> Arc<SudoJudge> {
    let timeout = Duration::from_secs(config.budgets.wake_timeout_secs);
    let judge = SudoJudge::new(config.judge.clone(), timeout);
    Arc::new(judge.with_fallback(config.fallback_judge.clone()))
}

fn engine(config: CoordinatorConfig) -> CoordResult<Engine> {
    let goal = GoalPolicy::load(&config.goal_path)?;
    let dependencies = Dependencies {
        judge: judge(&config),
        clock: Arc::new(SystemClock),
        telegram: TelegramSender::from_config(&config.telegram)?,
    };
    Engine::new(config, goal, dependencies)
}

async fn run(config: CoordinatorConfig) -> CoordResult<()> {
    if current_euid() == 0 {
        return Err(CoordError::Startup("do not run it as root".into()));
    }
    config.judge.require_separate_account()?;
    ensure_private_dir_tree(&config.state_dir)?;
    let server = control::bind(&config.control_socket())?;
    let engine = Arc::new(engine(config)?);
    Box::pin(engine.startup()).await?;
    let (stop, shutdown) = shutdown_signal_pair();
    let control = tokio::spawn(control::serve(
        server,
        Arc::clone(&engine),
        shutdown.clone(),
    ));
    let result = Box::pin(engine.run(shutdown)).await;
    stop.send_replace(true);
    control
        .await
        .map_err(|error| CoordError::Io(std::io::Error::other(error)))??;
    result
}

/// Stops the host itself unless a running daemon confirms that it did.
async fn emergency_stop(config: CoordinatorConfig) -> CoordResult<Value> {
    let error = match control::call(&config.control_socket(), ControlOp::EmergencyStop).await {
        Ok(report) => return Ok(report),
        Err(error) => error,
    };
    if !control::is_offline(&error) {
        tracing::error!(%error, "the running daemon did not confirm the stop");
    }
    let judge = judge(&config);
    let report = Box::pin(stop_offline(config, judge, Arc::new(SystemClock))).await?;
    Ok(json!(report))
}

async fn reset_emergency_stop(config: &CoordinatorConfig, reconciled: bool) -> CoordResult<Value> {
    if !reconciled {
        return Err(CoordError::Startup(format!(
            "read {}, resolve its failures, then pass --reconciled",
            config.interlock().display()
        )));
    }
    match control::call(&config.control_socket(), ControlOp::Status).await {
        Err(error) if control::is_offline(&error) => {}
        Err(error) => return Err(error),
        Ok(_) => return Err(CoordError::Startup("stop the running daemon first".into())),
    }
    std::fs::remove_file(config.interlock())?;
    Ok(json!({ "reset": true }))
}
