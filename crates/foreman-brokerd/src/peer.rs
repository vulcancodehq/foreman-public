//! Kernel peer-credential authentication and UID-to-role resolution for `foreman-brokerd`.
//!
//! Peers are authenticated strictly from kernel-provided Unix domain socket credentials
//! via `foreman_ipc::peer`. Caller-supplied UID claims and environment variables are never trusted.

pub use foreman_ipc::peer::{
    Clock, OsPeerAuthenticator, PeerAuthenticator, PeerCredentials, PeerMapError, SystemClock,
    UidRoleMap, current_euid, peer_credentials, resolve_username_uid,
};
