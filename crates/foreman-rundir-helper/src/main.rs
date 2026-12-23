#![forbid(unsafe_code)]

mod source_digest;

use std::ffi::OsString;
use std::process;

use foreman_ipc::current_euid;
use foreman_ipc::privilege::rundir::{HelperRequest, RundirRoots, SystemAccounts};
use foreman_protocol::{EXIT_OK, EXIT_USAGE_OR_ERROR};

fn main() {
    if asks_for_source_digest(std::env::args_os().skip(1)) {
        println!("{}", source_digest::SOURCE_DIGEST);
        process::exit(EXIT_OK);
    }
    let result = authorize(current_euid(), std::env::args_os().skip(1)).and_then(|request| {
        request
            .run(&RundirRoots::system(), &SystemAccounts)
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

fn asks_for_source_digest(args: impl IntoIterator<Item = OsString>) -> bool {
    args.into_iter().eq(["--source-digest"])
}

fn authorize(euid: u32, args: impl IntoIterator<Item = OsString>) -> Result<HelperRequest, String> {
    if euid != 0 {
        return Err("the rundir helper must run as root".to_owned());
    }
    HelperRequest::from_args(args)
}

#[cfg(test)]
mod tests;
