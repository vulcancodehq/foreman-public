//! CLI entrypoint for the Foreman v2 30-lane multi-project stress & soak benchmark.

use std::process::ExitCode;

use clap::Parser;
use foreman_bench::{SoakConfig, run_soak};

#[derive(Debug, Parser)]
#[command(
    name = "foreman-bench",
    about = "Run the Foreman v2 30-lane x 8-repo stress and soak benchmark"
)]
struct Cli {
    /// Emit machine-readable JSON `BenchReport` to stdout.
    #[arg(long)]
    json: bool,

    /// Total active issues/lanes to drive across repositories.
    #[arg(long, default_value_t = 30)]
    lanes: usize,

    /// Number of repositories to register and distribute lanes across.
    #[arg(long, default_value_t = 8)]
    repos: usize,

    /// Maximum simultaneously live coding lanes before decoupled parking.
    #[arg(long, default_value_t = 14)]
    max_coding: u32,

    /// Global build semaphore concurrency cap.
    #[arg(long, default_value_t = 6)]
    max_builds: u32,

    /// Number of concurrent Unix-socket RPC requests in Stage D.
    #[arg(long, default_value_t = 200)]
    rpc_requests: usize,

    /// Number of concurrent build-slot jobs in Stage B.
    #[arg(long, default_value_t = 18)]
    build_jobs: usize,

    /// Number of sequential `main` churn pushes in Stage C.
    #[arg(long, default_value_t = 4)]
    churn_pushes: usize,
}

fn main() -> ExitCode {
    match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime.block_on(run()),
        Err(err) => {
            eprintln!("foreman-bench: failed to start runtime: {err}");
            ExitCode::from(2)
        }
    }
}

async fn run() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(err) => {
            let _ = err.print();
            return if err.exit_code() == 0 {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(2)
            };
        }
    };

    let config = SoakConfig {
        repos: cli.repos,
        lanes: cli.lanes,
        max_active_coding: cli.max_coding,
        max_builds: cli.max_builds,
        rpc_requests: cli.rpc_requests,
        build_jobs: cli.build_jobs,
        churn_pushes: cli.churn_pushes,
        enforce_strict_slas: true,
    };

    match run_soak(config).await {
        Ok(report) => {
            if cli.json {
                match serde_json::to_string_pretty(&report) {
                    Ok(json) => println!("{json}"),
                    Err(err) => {
                        eprintln!("foreman-bench: failed to serialize report: {err}");
                        return ExitCode::from(2);
                    }
                }
            } else {
                print!("{}", report.render_human());
            }
            if report.passed {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            }
        }
        Err(err) => {
            eprintln!("foreman-bench: error: {err}");
            ExitCode::from(2)
        }
    }
}
