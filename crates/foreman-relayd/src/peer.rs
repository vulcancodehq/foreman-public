//! Kernel peer-credential authentication for `foreman-relayd`.
//!
//! `PeerRole::LanePrimary` (`foreman-lane`) and `PeerRole::LaneRouted` (`foreman-routed`) may
//! invoke allowlisted relay operations with valid capabilities. `PeerRole::Founder` is permitted
//! strictly for `relay.ping`, `relay.policy`, `relay.restart`, `relay.classify_workflow_pr` and
//! `relay.workflow_land`, and is hard-refused for all other operations. Lanes are refused the last
//! four. Every other UID is hard-refused at connection accept.

pub use foreman_ipc::lane_account_for_role;
pub use foreman_ipc::peer::{
    Clock, OsPeerAuthenticator, PeerAuthenticator, PeerCredentials, PeerMapError, SystemClock,
    UidRoleMap, current_euid, peer_credentials, resolve_username_uid,
};
use foreman_protocol::PeerRole;

/// Returns `true` for peer roles permitted to connect to `foreman-relayd`.
///
/// `PeerRole::Founder` is permitted solely for the operations in the module documentation; all other
/// ops require a lane account from [`lane_account_for_role`].
pub const fn is_connection_allowed(role: Option<PeerRole>) -> bool {
    matches!(
        role,
        Some(PeerRole::LanePrimary | PeerRole::LaneRouted | PeerRole::Founder)
    )
}
