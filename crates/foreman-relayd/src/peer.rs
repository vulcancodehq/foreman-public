//! Kernel peer-credential authentication for `foreman-relayd`.
//!
//! `PeerRole::LanePrimary` (`foreman-lane`) and `PeerRole::LaneRouted` (`foreman-routed`) may
//! invoke allowlisted relay operations with valid capabilities. `PeerRole::Founder` is permitted
//! strictly for `relay.ping` health checks and `relay.restart`, and is hard-refused for all other
//! operations. Every other UID is hard-refused at connection accept.

pub use foreman_ipc::peer::{
    Clock, OsPeerAuthenticator, PeerAuthenticator, PeerCredentials, PeerMapError, SystemClock,
    UidRoleMap, current_euid, peer_credentials, resolve_username_uid,
};
use foreman_protocol::{LaneAccount, PeerRole};

/// Returns `true` for peer roles permitted to connect to `foreman-relayd`.
///
/// `PeerRole::Founder` is permitted solely for `relay.ping` and `relay.restart`; all other ops
/// require [`lane_account_for_role`] (`LanePrimary` or `LaneRouted`).
pub const fn is_connection_allowed(role: Option<PeerRole>) -> bool {
    matches!(
        role,
        Some(PeerRole::LanePrimary | PeerRole::LaneRouted | PeerRole::Founder)
    )
}

/// Derives the required [`LaneAccount`] strictly from the kernel-authenticated [`PeerRole`].
///
/// Only [`PeerRole::LanePrimary`] and [`PeerRole::LaneRouted`] may invoke capability-bound relay
/// operations. Every other role (including `Founder`, `Reviewer`, `Qa`, `Relay`, `Broker`,
/// `Diagnostic`, or unmapped `None`) returns `None` and is hard-refused.
pub const fn lane_account_for_role(role: Option<PeerRole>) -> Option<LaneAccount> {
    match role {
        Some(PeerRole::LanePrimary) => Some(LaneAccount::Primary),
        Some(PeerRole::LaneRouted) => Some(LaneAccount::Routed),
        _ => None,
    }
}
