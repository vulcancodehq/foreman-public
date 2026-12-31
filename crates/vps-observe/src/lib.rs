//! Root-owned read-only observer of one host and its Foreman guests.
//!
//! One process answers one JSON request from stdin. Every answer is projected to a fixed schema.

mod child;
mod config;
mod error;
mod host_config;
mod io;
mod policy;
mod request;
mod session;
mod slots;
mod strict_json;
mod text;
mod verbs;

pub use config::{Limits, RuntimeConfig, Tools};
pub use error::ObserveError;
pub use io::{Streams, watch_signals};

use host_config::HostConfig;
use slots::Pool;

/// Answers the request on `streams.stdin`. Holds a slot before it reads the first byte.
pub fn run(config: &RuntimeConfig, streams: Streams<'_>) -> Result<(), ObserveError> {
    let admission = slots::acquire(config, Pool::Admission)?;
    let bytes = io::read_request(&config.limits, &streams)?;
    let request = request::parse(&bytes)?;
    let host = HostConfig::load(config)?;
    verbs::answer(config, &host, &streams, request, admission)
}
