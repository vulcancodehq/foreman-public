//! Dual-socket channel identity, peer role mapping, and injectable clock for `foreman-qad`,
//! delegating OS kernel peer credentials and UID lookups to `foreman_ipc::peer`.

pub use foreman_ipc::{
    Clock, OsPeerAuthenticator, PeerAuthenticator, PeerCredentials, PeerMapError, SystemClock,
    UidRoleMap, resolve_username_uid,
};
use foreman_protocol::PeerRole;
use serde::{Deserialize, Serialize};

/// Channel bound to one of `foreman-qad`'s two Unix domain sockets.
/// Determined strictly by which listener accepted the connection, NEVER by caller env/params.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, strum::IntoStaticStr)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum QaChannel {
    Lane,
    Founder,
}

impl QaChannel {
    pub fn as_str(self) -> &'static str {
        self.into()
    }
}

/// Returns `true` only when `role` is permitted to connect to `channel`.
pub const fn is_peer_allowed_on_channel(channel: QaChannel, role: Option<PeerRole>) -> bool {
    match channel {
        QaChannel::Lane => matches!(
            role,
            Some(PeerRole::LanePrimary | PeerRole::LaneRouted | PeerRole::Founder)
        ),
        QaChannel::Founder => matches!(role, Some(PeerRole::Founder)),
    }
}
