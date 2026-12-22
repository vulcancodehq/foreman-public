//! Peer role mapping and injectable clock for `foreman-reviewerd`, delegating OS kernel
//! peer credentials and UID lookups to `foreman_ipc::peer`.

pub use foreman_ipc::{
    Clock, OsPeerAuthenticator, PeerAuthenticator, PeerCredentials, PeerMapError, SystemClock,
    UidRoleMap, resolve_username_uid,
};
use foreman_protocol::PeerRole;

/// Only `LanePrimary`, `LaneRouted`, and `Founder` may connect to `reviewer.sock`.
pub const fn is_peer_role_allowed(role: Option<PeerRole>) -> bool {
    matches!(
        role,
        Some(PeerRole::LanePrimary | PeerRole::LaneRouted | PeerRole::Founder)
    )
}
