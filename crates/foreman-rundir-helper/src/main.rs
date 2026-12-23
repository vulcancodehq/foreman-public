#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::process;

use foreman_ipc::current_euid;
use foreman_ipc::privilege::rundir::{RundirLayout, RundirRequest, RundirRoots, SystemAccounts};
use foreman_protocol::{EXIT_OK, EXIT_USAGE_OR_ERROR};

fn main() {
    let result = authorize(current_euid(), std::env::args_os().skip(1)).and_then(|request| {
        RundirLayout::resolve(&RundirRoots::system(), &request, &SystemAccounts)
            .and_then(|layout| layout.provision())
            .map_err(|err| err.to_string())
    });
    process::exit(match result {
        Ok(()) => EXIT_OK,
        Err(err) => {
            eprintln!("foreman-rundir-helper: {err}");
            EXIT_USAGE_OR_ERROR
        }
    });
}

fn authorize(euid: u32, args: impl IntoIterator<Item = OsString>) -> Result<RundirRequest, String> {
    if euid != 0 {
        return Err("the rundir helper must run as root".to_owned());
    }
    RundirRequest::from_args(args)
}

#[cfg(test)]
mod tests;
