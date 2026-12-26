#![forbid(unsafe_code)]

use std::os::fd::AsFd as _;
use std::process::ExitCode;

use vps_observe::{ObserveError, RuntimeConfig, Streams, run, watch_signals};

fn main() -> ExitCode {
    match observe() {
        Ok(()) | Err(ObserveError::Disconnected) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("vps-observe: {error}");
            ExitCode::from(2)
        }
    }
}

fn observe() -> Result<(), ObserveError> {
    if std::env::args_os().len() > 1 {
        return Err(ObserveError::Arguments);
    }
    let stop = watch_signals()?;
    let (stdin, stdout) = (std::io::stdin(), std::io::stdout());
    let streams = Streams {
        stdin: stdin.as_fd(),
        stdout: stdout.as_fd(),
        stop: stop.as_fd(),
    };
    run(&RuntimeConfig::default(), streams)
}
