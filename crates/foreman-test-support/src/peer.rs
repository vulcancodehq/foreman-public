//! Switchable test peer authenticator and canonical 8-role UID map (no `/etc/passwd` lookup).

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use foreman_ipc::{IpcError, PeerAuthenticator, PeerCredentials, UidRoleMap};
use foreman_protocol::PeerRole;
use tokio::net::UnixStream;
use tokio::sync::Notify;

use crate::fixture;

pub const UID_FOUNDER: u32 = 501;
pub const UID_LANE_PRIMARY: u32 = 502;
pub const UID_LANE_ROUTED: u32 = 503;
pub const UID_RELAY: u32 = 504;
pub const UID_REVIEWER: u32 = 505;
pub const UID_QA: u32 = 506;
pub const UID_DIAGNOSTIC: u32 = 507;
pub const UID_BROKER: u32 = 508;
pub const UID_UNKNOWN: u32 = 9999;

/// Builds a canonical 8-role [`UidRoleMap`] with deterministic synthetic UIDs.
pub fn test_uid_role_map() -> UidRoleMap {
    let mut map = UidRoleMap::new();
    for (uid, role) in [
        (UID_FOUNDER, PeerRole::Founder),
        (UID_LANE_PRIMARY, PeerRole::LanePrimary),
        (UID_LANE_ROUTED, PeerRole::LaneRouted),
        (UID_RELAY, PeerRole::Relay),
        (UID_REVIEWER, PeerRole::Reviewer),
        (UID_QA, PeerRole::Qa),
        (UID_DIAGNOSTIC, PeerRole::Diagnostic),
        (UID_BROKER, PeerRole::Broker),
    ] {
        fixture(map.insert(uid, role), "test UIDs must be distinct");
    }
    map
}

/// Switchable [`PeerAuthenticator`] for testing multi-role Unix socket authorization boundaries.
#[derive(Debug)]
pub struct SwitchPeerAuth {
    uid: AtomicU32,
    on_auth: Notify,
}

impl SwitchPeerAuth {
    pub fn new(uid: u32) -> Self {
        Self {
            uid: AtomicU32::new(uid),
            on_auth: Notify::new(),
        }
    }

    pub fn arc(uid: u32) -> Arc<Self> {
        Arc::new(Self::new(uid))
    }

    pub fn set_uid(&self, uid: u32) {
        self.uid.store(uid, Ordering::SeqCst);
    }

    pub fn uid(&self) -> u32 {
        self.uid.load(Ordering::SeqCst)
    }

    pub fn notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.on_auth.notified()
    }
}

impl PeerAuthenticator for SwitchPeerAuth {
    fn authenticate(&self, _stream: &UnixStream) -> Result<PeerCredentials, IpcError> {
        let uid = self.uid.load(Ordering::SeqCst);
        self.on_auth.notify_waiters();
        Ok(PeerCredentials {
            uid,
            gid: uid,
            pid: Some(4242),
        })
    }
}
