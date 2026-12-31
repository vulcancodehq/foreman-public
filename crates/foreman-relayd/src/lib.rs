//! `foreman-relayd`: capability-enforced GitHub relay daemon.
//!
//! Authenticates `foreman-lane` and `foreman-routed` via kernel peer credentials
//! (`getpeereid` / `SO_PEERCRED`), verifies per-request HMAC-SHA256 capability tokens, enforces
//! strict repository-scoped allowlists, fetches transient installation tokens from
//! `foreman-brokerd` for GraphQL requests and isolated GitHub CLI subprocesses. Responses
//! scrub installation tokens before they cross the lane boundary. The founder may
//! call only the operations that [`peer`] lists.

pub mod allowlist;
pub mod broker_client;
pub mod config;
mod gh_allowlist;
pub mod gh_exec;
pub mod peer;
pub mod proxy;
pub mod server;
mod workflow_commit;
mod workflow_landing;
