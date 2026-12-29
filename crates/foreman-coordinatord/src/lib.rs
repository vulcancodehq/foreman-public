//! Deterministic supervisor for unattended Foreman work.
//!
//! It runs as the founder and never starts a model itself: every judgement runs as a separate
//! account through [`judge::JudgeRunner`]. It never merges a pull request or arms auto-merge.

pub mod config;
pub mod control;
pub mod engine;
pub mod error;
pub mod gates;
pub mod github;
pub mod health;
pub mod inspect;
pub mod judge;
pub mod notify;
pub mod scope;
pub mod services;
pub mod state;

pub use error::{CoordError, CoordResult};
