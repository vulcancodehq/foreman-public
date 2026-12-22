pub use foreman_ipc::{
    Clock, OsPeerAuthenticator, PeerAuthenticator, PeerCredentials, PeerMapError, SystemClock,
    UidRoleMap, resolve_username_uid,
};
use foreman_protocol::PeerRole;

/// Fail-closed authorization predicate for `diag.sock`: ONLY `Founder` and `Qa` are allowed.
pub const fn is_peer_role_allowed(role: Option<PeerRole>) -> bool {
    matches!(role, Some(PeerRole::Founder | PeerRole::Qa))
}
