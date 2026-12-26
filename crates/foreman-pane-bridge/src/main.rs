use std::process::ExitCode;

use clap::Parser as _;
use foreman_pane_bridge::cli::Cli;

fn main() -> ExitCode {
    match Cli::parse().run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("foreman-pane-bridge: {error}");
            ExitCode::from(2)
        }
    }
}
