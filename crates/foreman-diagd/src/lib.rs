//! Foreman v2 isolated diagnostic capture and PR-check daemon (`foreman-diagd`).
//!
//! Runs as unprivileged OS user `foreman-diagnostic` with ZERO GitHub tokens, ZERO model/API
//! keys, and ZERO broker access.

pub use foreman_git;

pub mod browser;
pub mod config;
pub mod peer;
pub mod recipe;
pub mod rpc;
pub mod service;
pub mod workspace;
