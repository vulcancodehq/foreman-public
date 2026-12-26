//! Mirrors Foreman lanes, reviews and Visual QA into read-only panes of `hc` and `herdr`.
//!
//! The crate has no async runtime and is linked by nothing but its own binary.

pub mod backend;
pub mod bridge;
pub mod cli;
pub mod fleet;
pub mod follower;
pub mod hub;
pub mod model;
pub mod observer;
pub mod osc;
pub mod process;
pub mod signals;
pub mod source;
pub mod store;
pub mod text;
pub mod wire;
