//! In-memory broker that signs lane capabilities and answers the verifier's broker operations.

use std::collections::HashSet;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use foreman_ipc::{BoxFuture, CapabilityBroker, CapabilitySyncState, IpcError, RevocationCheck};
use foreman_protocol::{
    CapClaims, CapabilityAudience, CapabilitySecret, LaneAccount, sign_capability,
};
use uuid::Uuid;

use crate::fixture;

struct BrokerState {
    generation: Uuid,
    key: [u8; 32],
    revoked: HashSet<Uuid>,
    is_reachable: bool,
}

impl BrokerState {
    fn boot() -> Self {
        let generation = Uuid::new_v4();
        let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
        let mut key = [0; 32];
        key[..16].copy_from_slice(first.as_bytes());
        key[16..].copy_from_slice(second.as_bytes());
        Self {
            generation,
            key,
            revoked: HashSet::new(),
            is_reachable: true,
        }
    }
}

pub struct FakeCapabilityBroker(Mutex<BrokerState>);

impl Default for FakeCapabilityBroker {
    fn default() -> Self {
        Self(Mutex::new(BrokerState::boot()))
    }
}

impl FakeCapabilityBroker {
    pub fn arc() -> Arc<Self> {
        Arc::default()
    }

    fn state(&self) -> MutexGuard<'_, BrokerState> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn sign(&self, claims: &CapClaims) -> String {
        let secret = CapabilitySecret::new(self.state().key);
        fixture(sign_capability(&secret, claims), "sign test capability")
    }

    pub fn revoke(&self, cap_id: Uuid) {
        self.state().revoked.insert(cap_id);
    }

    pub fn restart(&self) {
        *self.state() = BrokerState::boot();
    }

    pub fn set_reachable(&self, is_reachable: bool) {
        self.state().is_reachable = is_reachable;
    }

    fn answer<T: Send + 'static>(
        &self,
        read: impl FnOnce(&BrokerState) -> T,
    ) -> BoxFuture<'_, Result<T, IpcError>> {
        let state = self.state();
        let answer = if state.is_reachable {
            Ok(read(&state))
        } else {
            Err(IpcError::Io(io::ErrorKind::ConnectionRefused.into()))
        };
        Box::pin(std::future::ready(answer))
    }
}

impl CapabilityBroker for FakeCapabilityBroker {
    fn sync_capability_state(&self) -> BoxFuture<'_, Result<CapabilitySyncState, IpcError>> {
        self.answer(|state| CapabilitySyncState {
            generation: state.generation,
            secret: CapabilitySecret::new(state.key),
            revoked_cap_ids: state.revoked.iter().copied().collect(),
        })
    }

    fn is_revoked(&self, cap_id: Uuid) -> BoxFuture<'_, Result<RevocationCheck, IpcError>> {
        self.answer(|state| RevocationCheck {
            generation: state.generation,
            revoked: state.revoked.contains(&cap_id),
        })
    }
}

pub fn lane_claims(repo: &str, issue: u64, account: LaneAccount, exp_unix: i64) -> CapClaims {
    CapClaims {
        cap_id: Uuid::new_v4(),
        aud: CapabilityAudience::Relay,
        repo: repo.to_owned(),
        issue,
        attempt_id: Uuid::new_v4(),
        account,
        exp_unix,
        workflow_grants: Vec::new(),
    }
}
