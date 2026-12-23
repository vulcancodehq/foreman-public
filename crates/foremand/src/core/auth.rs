use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use foreman_ipc::{IpcError, PeerCredentials, resolve_user_uid};
use foreman_protocol::{
    CAPABILITY_TOKEN_VERSION, CapClaims, CapabilitySecret, ExpectedBinding, LaneAccount, LaneState,
    RpcError, sha256_hex, verify_capability,
};
use foreman_store::LaneRecord;
use secrecy::ExposeSecret;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::sync::{Notify, broadcast, watch};
use tokio::task::JoinHandle;
use tracing::{debug, warn};
use uuid::Uuid;

use super::DaemonCore;
use crate::broker::{MAX_CAPABILITY_TTL_SECS, MintedLaneCapability};
use crate::config::LaneIdentityPolicy;
use crate::error::{ERR_FORBIDDEN, ForemandError, ForemandResult};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingRevocation {
    pub cap_id: Uuid,
    pub exp_unix: i64,
}

#[derive(Clone)]
struct RegisteredLaneCap {
    token_sha256: [u8; 32],
    claims: CapClaims,
}

impl RegisteredLaneCap {
    fn matches(&self, token: &str, claims: &CapClaims) -> bool {
        let presented_sha: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        bool::from(presented_sha.ct_eq(&self.token_sha256)) && self.claims == *claims
    }
}

const PARKED_CAP_LIMIT: usize = 256;

pub(crate) enum ParkArmedAuthorization {
    Active(CapClaims),
    Parked(CapClaims),
}

impl ParkArmedAuthorization {
    pub(crate) fn claims(&self) -> &CapClaims {
        match self {
            Self::Active(claims) | Self::Parked(claims) => claims,
        }
    }
}

/// Wakes the revocation retry worker when dropped, including when its holder is cancelled.
pub(crate) struct RevocationWake<'a>(&'a Notify);

impl Drop for RevocationWake<'_> {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

pub(super) struct LaneAuth {
    pending_revocations_fallback: Mutex<BTreeMap<Uuid, i64>>,
    active_lane_caps: Mutex<HashMap<Uuid, RegisteredLaneCap>>,
    parked_lane_caps: Mutex<HashMap<Uuid, RegisteredLaneCap>>,
    revoked_cap_ids: Mutex<HashMap<Uuid, i64>>,
    cap_revoked_tx: broadcast::Sender<Uuid>,
    capability_secret: Option<CapabilitySecret>,
    revocation_notify: Notify,
    lane_user_uids: LaneUserUids,
}

impl LaneAuth {
    pub(super) fn new(policy: &LaneIdentityPolicy) -> Self {
        let (cap_revoked_tx, _) = broadcast::channel(256);
        Self {
            pending_revocations_fallback: Mutex::new(BTreeMap::new()),
            active_lane_caps: Mutex::new(HashMap::new()),
            parked_lane_caps: Mutex::new(HashMap::new()),
            revoked_cap_ids: Mutex::new(HashMap::new()),
            cap_revoked_tx,
            capability_secret: None,
            revocation_notify: Notify::new(),
            lane_user_uids: LaneUserUids::load(policy, resolve_user_uid),
        }
    }
}

impl DaemonCore {
    pub fn with_capability_secret(mut self, secret: CapabilitySecret) -> Self {
        self.auth.capability_secret = Some(secret);
        self
    }

    pub(crate) fn allowed_lane_uids(&self) -> Vec<u32> {
        let mut uids = self.config.lane_uids.clone();
        for account in [LaneAccount::Primary, LaneAccount::Routed] {
            if let Ok(Some(uid)) = self
                .auth
                .lane_user_uids
                .for_account(&self.config.lane_identity, account)
                && !uids.contains(&uid)
            {
                uids.push(uid);
            }
        }
        uids
    }

    /// Records the SHA-256 digest and claims of a newly minted lane capability token so
    /// `foremand-lane.sock` can authenticate the lane without needing broker secret sync.
    pub fn register_minted_capability(&self, minted: &MintedLaneCapability) {
        let now = self.clock.now_unix();
        self.register_lane_token(minted.token.expose_secret(), &minted.claims, now);
    }

    fn register_lane_token(&self, token: &str, claims: &CapClaims, now: i64) {
        let mut guard = self
            .auth
            .active_lane_caps
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.retain(|_, entry| entry.claims.exp_unix > now);
        guard.insert(
            claims.cap_id,
            RegisteredLaneCap {
                token_sha256: Sha256::digest(token.as_bytes()).into(),
                claims: claims.clone(),
            },
        );
    }

    pub(crate) fn remember_parked_capability(&self, cap_id: Uuid) {
        let now = self.clock.now_unix();
        let registered = self
            .auth
            .active_lane_caps
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&cap_id)
            .filter(|entry| entry.claims.exp_unix > now)
            .cloned();
        let Some(registered) = registered else { return };
        let mut parked = self
            .auth
            .parked_lane_caps
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        parked.retain(|_, entry| entry.claims.exp_unix > now);
        if parked.len() == PARKED_CAP_LIMIT
            && let Some(id) = parked
                .iter()
                .min_by_key(|(id, entry)| (entry.claims.exp_unix, **id))
                .map(|(id, _)| *id)
        {
            parked.remove(&id);
        }
        parked.insert(cap_id, registered);
    }

    /// Immediately removes `cap_id` from the in-memory lane capability registry,
    /// records it in the local revocation set, and notifies any active lane streams.
    pub fn unregister_capability(&self, cap_id: Uuid, exp_unix: Option<i64>) {
        let now = self.clock.now_unix();
        self.auth
            .active_lane_caps
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&cap_id);
        let exp = exp_unix.unwrap_or_else(|| now.saturating_add(MAX_CAPABILITY_TTL_SECS));
        {
            let mut revoked = self
                .auth
                .revoked_cap_ids
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            revoked.retain(|_, &mut e| e > now);
            revoked
                .entry(cap_id)
                .and_modify(|existing| *existing = (*existing).max(exp))
                .or_insert(exp);
        }
        let _ = self.auth.cap_revoked_tx.send(cap_id);
    }

    pub fn is_cap_revoked_locally(&self, cap_id: Uuid) -> bool {
        let now = self.clock.now_unix();
        self.auth
            .revoked_cap_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&cap_id)
            .is_some_and(|&exp| exp > now)
    }

    fn is_cap_in_pending_fallback(&self, cap_id: Uuid, now: i64) -> bool {
        let mut fb = self
            .auth
            .pending_revocations_fallback
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        fb.retain(|_, exp| *exp > now);
        fb.get(&cap_id).is_some_and(|&exp| exp > now)
    }

    async fn check_capability_revocations(&self, cap_id: Uuid, now: i64) -> Result<(), RpcError> {
        if self.is_cap_in_pending_fallback(cap_id, now) {
            return Err(RpcError::new(ERR_FORBIDDEN, "lane capability revoked"));
        }
        let revoked = self
            .store
            .is_capability_revoked(&cap_id.to_string(), now)
            .await
            .map_err(|err| {
                warn!(
                    cap_id = %cap_id,
                    error = %err,
                    "failed to read capability revocations from store; rejecting lane capability"
                );
                ForemandError::Store(err).to_rpc_error()
            })?;
        if revoked {
            return Err(RpcError::new(ERR_FORBIDDEN, "lane capability revoked"));
        }
        Ok(())
    }

    fn is_registered_lane_token(&self, token: &str, claims: &CapClaims) -> bool {
        self.auth
            .active_lane_caps
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&claims.cap_id)
            .is_some_and(|entry| entry.matches(token, claims))
    }

    async fn verify_unregistered_lane_token(
        &self,
        token: &str,
        claims: &CapClaims,
        now: i64,
    ) -> Result<(), RpcError> {
        if self.auth.capability_secret.is_some() {
            return self.verify_signed_lane_token(token, claims, now, |id| {
                self.is_cap_revoked_locally(id)
            });
        }
        let lane = self
            .store
            .get_lane(&claims.attempt_id.to_string())
            .await
            .map_err(|err| ForemandError::Store(err).to_rpc_error())?;
        if lane.is_some_and(|lane| is_stored_lane_token(&lane, token, claims)) {
            Ok(())
        } else {
            Err(forbidden("unknown or revoked lane capability"))
        }
    }

    fn verify_signed_lane_token(
        &self,
        token: &str,
        claims: &CapClaims,
        now: i64,
        is_revoked: impl Fn(Uuid) -> bool,
    ) -> Result<(), RpcError> {
        let Some(ref secret) = self.auth.capability_secret else {
            return Err(RpcError::new(
                ERR_FORBIDDEN,
                "unknown or revoked lane capability",
            ));
        };
        let binding = ExpectedBinding::Lane {
            aud: claims.aud,
            repo: &claims.repo,
            issue: claims.issue,
            attempt_id: claims.attempt_id,
            account: claims.account,
        };
        verify_capability(secret, token, now, binding, is_revoked)
            .map_err(|e| RpcError::new(ERR_FORBIDDEN, e.to_string()))?;
        Ok(())
    }

    pub fn subscribe_revocations(&self) -> broadcast::Receiver<Uuid> {
        self.auth.cap_revoked_tx.subscribe()
    }

    /// Verifies token authenticity, expiry and revocation, then binds the kernel peer
    /// and capability to the matching active lane record. A token minted before the daemon
    /// restarted is authentic if its digest is the one stored with the lane.
    pub async fn verify_lane_capability(
        &self,
        token: &str,
        peer: PeerCredentials,
        founder_uid: u32,
    ) -> Result<CapClaims, RpcError> {
        let claims = parse_unverified_cap_claims(token)
            .ok_or_else(|| forbidden("malformed lane capability"))?;
        let now = self.clock.now_unix();
        if now >= claims.exp_unix {
            return Err(forbidden("lane capability expired"));
        }
        if self.is_cap_revoked_locally(claims.cap_id) {
            return Err(forbidden("lane capability revoked"));
        }
        let is_registered = self.is_registered_lane_token(token, &claims);
        if !is_registered {
            self.verify_unregistered_lane_token(token, &claims, now)
                .await?;
        }
        self.check_capability_revocations(claims.cap_id, now)
            .await?;

        self.auth.lane_user_uids.verify_peer(
            &self.config.lane_identity,
            claims.account,
            peer.uid,
            founder_uid,
        )?;
        self.check_lane_binding(&claims).await?;
        if !is_registered {
            self.register_lane_token(token, &claims, now);
        }
        Ok(claims)
    }

    pub(crate) async fn verify_lane_capability_for_park_armed(
        &self,
        token: &str,
        peer: PeerCredentials,
        founder_uid: u32,
        pr_number: u64,
    ) -> Result<ParkArmedAuthorization, RpcError> {
        let error = match self.verify_lane_capability(token, peer, founder_uid).await {
            Ok(claims) => return Ok(ParkArmedAuthorization::Active(claims)),
            Err(error) => error,
        };
        let claims = parse_unverified_cap_claims(token).ok_or_else(|| error.clone())?;
        let now = self.clock.now_unix();
        if now >= claims.exp_unix {
            return Err(error);
        }
        let registered_ok = {
            let mut parked = self
                .auth
                .parked_lane_caps
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            parked.retain(|_, entry| entry.claims.exp_unix > now);
            parked
                .get(&claims.cap_id)
                .is_some_and(|entry| entry.matches(token, &claims))
        };
        if !registered_ok
            && self
                .verify_signed_lane_token(token, &claims, now, |_| false)
                .is_err()
        {
            return Err(error);
        }
        self.auth.lane_user_uids.verify_peer(
            &self.config.lane_identity,
            claims.account,
            peer.uid,
            founder_uid,
        )?;
        let lane = self.capability_lane(&claims).await?;
        if lane.state != LaneState::ParkedArmed
            || lane.pr_number != Some(pr_number)
            || !lane_matches_capability(&lane, &claims)
        {
            return Err(error);
        }
        Ok(ParkArmedAuthorization::Parked(claims))
    }

    async fn capability_lane(&self, claims: &CapClaims) -> Result<LaneRecord, RpcError> {
        let attempt_str = claims.attempt_id.to_string();
        self.store
            .get_lane(&attempt_str)
            .await
            .map_err(|e| ForemandError::Store(e).to_rpc_error())?
            .ok_or_else(|| forbidden("lane attempt not found for capability"))
    }

    async fn check_lane_binding(&self, claims: &CapClaims) -> Result<(), RpcError> {
        let lane = self.capability_lane(claims).await?;
        if self.is_cap_revoked_locally(claims.cap_id) {
            return Err(forbidden("lane capability revoked"));
        }
        if !lane.state.is_live() {
            return Err(forbidden("lane is no longer active for this capability"));
        }
        if !lane_matches_capability(&lane, claims) {
            return Err(forbidden("capability does not match active lane binding"));
        }
        Ok(())
    }

    pub async fn pending_revocations(&self) -> ForemandResult<Vec<PendingRevocation>> {
        self.list_pending_revocations_at(self.clock.now_unix())
            .await
    }

    async fn enqueue_pending_revocation(&self, cap_id: Uuid, exp_unix: i64) -> ForemandResult<()> {
        let queued = match self
            .store
            .enqueue_pending_revocation(&cap_id.to_string(), exp_unix)
            .await
        {
            Ok(()) => {
                let mut fb = self
                    .auth
                    .pending_revocations_fallback
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if fb.get(&cap_id).is_some_and(|&old| old <= exp_unix) {
                    fb.remove(&cap_id);
                }
                Ok(())
            }
            Err(err) => {
                self.auth
                    .pending_revocations_fallback
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .entry(cap_id)
                    .and_modify(|e| *e = (*e).max(exp_unix))
                    .or_insert(exp_unix);
                Err(err.into())
            }
        };
        self.notify_revocation_retry();
        queued
    }

    async fn remove_pending_revocation(&self, cap_id: Uuid) {
        self.auth
            .pending_revocations_fallback
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&cap_id);
        let _ = self
            .store
            .remove_pending_revocation(&cap_id.to_string())
            .await;
    }

    async fn flush_fallback_revocations(&self, now: i64) {
        let snapshot: Vec<(Uuid, i64)> = {
            let mut fb = self
                .auth
                .pending_revocations_fallback
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            fb.retain(|_, exp| *exp > now);
            fb.iter().map(|(&id, &exp)| (id, exp)).collect()
        };
        for (cap_id, exp_unix) in snapshot {
            if self
                .store
                .enqueue_pending_revocation(&cap_id.to_string(), exp_unix)
                .await
                .is_ok()
            {
                let mut fb = self
                    .auth
                    .pending_revocations_fallback
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if fb.get(&cap_id).is_some_and(|&cur| cur <= exp_unix) {
                    fb.remove(&cap_id);
                }
            } else {
                break;
            }
        }
    }

    async fn list_pending_revocations_at(
        &self,
        now: i64,
    ) -> ForemandResult<Vec<PendingRevocation>> {
        let mut merged: BTreeMap<Uuid, i64> = BTreeMap::new();
        let db_res = self.store.list_unexpired_pending_revocations(now).await;
        if let Ok(rows) = &db_res {
            for row in rows {
                if let Ok(id) = Uuid::parse_str(&row.cap_id) {
                    merged
                        .entry(id)
                        .and_modify(|e| *e = (*e).max(row.exp_unix))
                        .or_insert(row.exp_unix);
                }
            }
        }
        {
            let mut fb = self
                .auth
                .pending_revocations_fallback
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            fb.retain(|_, exp| *exp > now);
            for (&id, &exp) in fb.iter() {
                merged
                    .entry(id)
                    .and_modify(|e| *e = (*e).max(exp))
                    .or_insert(exp);
            }
        }
        if let Err(err) = db_res
            && merged.is_empty()
        {
            return Err(err.into());
        }
        Ok(merged
            .into_iter()
            .map(|(cap_id, exp_unix)| PendingRevocation { cap_id, exp_unix })
            .collect())
    }

    pub fn notify_revocation_retry(&self) {
        self.auth.revocation_notify.notify_one();
    }

    pub(crate) fn revocation_wake(&self) -> RevocationWake<'_> {
        RevocationWake(&self.auth.revocation_notify)
    }

    /// Returns `true` once every store write queued before this call has finished, including one
    /// whose caller was cancelled.
    async fn flush_revocation_writes(&self) -> bool {
        self.store
            .prune_expired_pending_revocations(self.clock.now_unix())
            .await
            .inspect_err(|err| warn!(error = %err, "failed to prune the pending revocation queue"))
            .is_ok()
    }

    async fn revoke_and_clear_pending(
        &self,
        cap_id: Uuid,
        exp_unix: Option<i64>,
    ) -> ForemandResult<bool> {
        let revoked = self.broker.revoke_capability(cap_id, exp_unix).await?;
        self.remove_pending_revocation(cap_id).await;
        Ok(revoked)
    }

    pub(crate) async fn record_local_revocation(&self, cap_id: Uuid, exp_unix: Option<i64>) {
        let now = self.clock.now_unix();
        let exp = exp_unix.unwrap_or_else(|| now.saturating_add(MAX_CAPABILITY_TTL_SECS));
        self.unregister_capability(cap_id, Some(exp));
        if exp > now
            && let Err(error) = self
                .store
                .record_capability_revocation(&cap_id.to_string(), exp)
                .await
        {
            warn!(%cap_id, %error, "failed to persist local capability revocation");
        }
    }

    pub async fn revoke_or_enqueue_capability(
        &self,
        cap_id: Uuid,
        exp_unix: Option<i64>,
    ) -> ForemandResult<bool> {
        self.record_local_revocation(cap_id, exp_unix).await;
        let now = self.clock.now_unix();
        match self.revoke_and_clear_pending(cap_id, exp_unix).await {
            Ok(revoked) => Ok(revoked),
            Err(err) => {
                let exp = exp_unix.unwrap_or_else(|| now + MAX_CAPABILITY_TTL_SECS);
                if exp <= now {
                    return Ok(false);
                }
                warn!(%cap_id, retryable = err.is_retryable(), error = %err, "queueing revocation");
                self.enqueue_pending_revocation(cap_id, exp).await?;
                Ok(false)
            }
        }
    }

    pub async fn retry_pending_revocations(&self) -> usize {
        let now = self.clock.now_unix();
        self.flush_fallback_revocations(now).await;
        let Ok(pending) = self.list_pending_revocations_at(now).await else {
            return 0;
        };
        for entry in &pending {
            if !self.is_cap_revoked_locally(entry.cap_id) {
                self.unregister_capability(entry.cap_id, Some(entry.exp_unix));
            }
        }
        let mut acked = 0usize;
        for entry in pending {
            match self.retry_revocation(&entry).await {
                Ok(acknowledged) => acked += usize::from(acknowledged),
                Err(err) => {
                    debug!(cap_id = %entry.cap_id, error = %err, "broker unavailable; deferring remaining revocations");
                    break;
                }
            }
        }
        acked
    }

    async fn retry_revocation(&self, entry: &PendingRevocation) -> ForemandResult<bool> {
        match self
            .revoke_and_clear_pending(entry.cap_id, Some(entry.exp_unix))
            .await
        {
            Ok(_) => Ok(true),
            Err(err) if err.is_retryable() => Err(err),
            Err(err) => {
                warn!(cap_id = %entry.cap_id, error = %err, "non-retryable broker error; retaining pending revocation");
                Ok(false)
            }
        }
    }

    async fn has_pending_revocations(&self) -> ForemandResult<bool> {
        self.list_pending_revocations_at(self.clock.now_unix())
            .await
            .map(|entries| !entries.is_empty())
            .inspect_err(|err| {
                warn!(error = %err, "failed to read the pending revocation queue; backing off");
            })
    }
}

fn is_stored_lane_token(lane: &LaneRecord, token: &str, claims: &CapClaims) -> bool {
    let presented = sha256_hex(token.as_bytes());
    lane.token_exp_unix == Some(claims.exp_unix)
        && lane
            .token_sha256
            .as_deref()
            .is_some_and(|stored| presented.as_bytes().ct_eq(stored.as_bytes()).into())
}

pub(crate) fn lane_matches_capability(lane: &LaneRecord, claims: &CapClaims) -> bool {
    lane.capability_id.as_deref() == Some(claims.cap_id.to_string().as_str())
        && lane.repo.eq_ignore_ascii_case(&claims.repo)
        && lane.issue == claims.issue
        && lane.account == claims.account
}

pub(crate) fn spawn_revocation_retry_loop(
    core: Arc<DaemonCore>,
    mut shutdown: watch::Receiver<bool>,
) -> JoinHandle<()> {
    let retry_interval = core.config.revocation_retry_interval;
    tokio::spawn(async move {
        tokio::select! {
            biased;
            _ = shutdown.wait_for(|requested| *requested) => {}
            () = run_revocation_retry_loop(core, retry_interval) => {}
        }
    })
}

async fn run_revocation_retry_loop(core: Arc<DaemonCore>, retry_interval: Duration) {
    loop {
        let notified = core.auth.revocation_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        let flushed = core.flush_revocation_writes().await;
        let back_off = match core.has_pending_revocations().await {
            Ok(false) => !flushed,
            Ok(true) => {
                core.retry_pending_revocations().await;
                if matches!(core.has_pending_revocations().await, Ok(false)) {
                    continue;
                }
                true
            }
            Err(_) => true,
        };

        tokio::select! {
            () = &mut notified => {}
            () = tokio::time::sleep(retry_interval), if back_off => {}
        }
    }
}

fn parse_unverified_cap_claims(token: &str) -> Option<CapClaims> {
    let mut parts = token.split('.');
    let version = parts.next()?;
    let payload_b64 = parts.next()?;
    let sig_b64 = parts.next()?;
    if parts.next().is_some()
        || version != CAPABILITY_TOKEN_VERSION
        || payload_b64.is_empty()
        || sig_b64.is_empty()
    {
        return None;
    }
    let payload_bytes = URL_SAFE_NO_PAD.decode(payload_b64).ok()?;
    serde_json::from_slice(&payload_bytes).ok()
}

fn forbidden(message: impl Into<String>) -> RpcError {
    RpcError::new(ERR_FORBIDDEN, message)
}

struct LaneUserUids {
    by_name: HashMap<String, Result<u32, RpcError>>,
}

impl LaneUserUids {
    fn load(
        policy: &LaneIdentityPolicy,
        mut resolve: impl FnMut(&str) -> Result<Option<u32>, IpcError>,
    ) -> Self {
        let mut by_name = HashMap::new();
        for name in policy.restricted_users() {
            by_name
                .entry(name.to_owned())
                .or_insert_with(|| match resolve(name) {
                    Ok(Some(uid)) => Ok(uid),
                    Ok(None) => Err(forbidden(format!(
                        "configured lane user {name:?} could not be resolved"
                    ))),
                    Err(err) => Err(forbidden(format!(
                        "failed to resolve lane user {name:?}: {err}"
                    ))),
                });
        }
        Self { by_name }
    }

    fn for_account(
        &self,
        policy: &LaneIdentityPolicy,
        account: LaneAccount,
    ) -> Result<Option<u32>, RpcError> {
        match policy {
            LaneIdentityPolicy::RestrictedUsers {
                primary_user,
                routed_user,
                ..
            } => {
                let name = match account {
                    LaneAccount::Primary => primary_user,
                    LaneAccount::Routed => routed_user,
                };
                self.by_name
                    .get(name)
                    .cloned()
                    .unwrap_or_else(|| {
                        Err(forbidden(format!(
                            "configured lane user {name:?} could not be resolved"
                        )))
                    })
                    .map(Some)
            }
            LaneIdentityPolicy::DropUidGid { primary, routed } => Ok(Some(match account {
                LaneAccount::Primary => primary.uid,
                LaneAccount::Routed => routed.uid,
            })),
            LaneIdentityPolicy::UnsafeCurrentUserForTests => Ok(None),
        }
    }

    fn verify_peer(
        &self,
        policy: &LaneIdentityPolicy,
        account: LaneAccount,
        peer_uid: u32,
        founder_uid: u32,
    ) -> Result<(), RpcError> {
        if peer_uid == founder_uid {
            return Ok(());
        }
        match self.for_account(policy, account)? {
            Some(expected_uid) if peer_uid == expected_uid => Ok(()),
            Some(_) => Err(forbidden("peer UID does not match capability lane account")),
            None => Err(forbidden(
                "non-founder peer UID is not authorized under current lane identity policy",
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use foreman_protocol::WatchEvent;
    use foreman_store::LaneTransition;
    use foreman_store::test_support::{make_repo, starting_lane};
    use foreman_test_support::AtomicClock;
    use tempfile::TempDir;
    use tokio::sync::oneshot;

    use super::*;
    use crate::test_support::{TEST_BASE_UNIX, test_daemon_config};
    use crate::{ForemandBuilder, InMemoryBrokerClient};

    #[tokio::test]
    async fn parking_commit_revokes_the_capability_after_its_caller_is_cancelled() {
        let tmp = TempDir::new().unwrap();
        let daemon = ForemandBuilder::new(test_daemon_config(tmp.path(), None))
            .without_lifecycle()
            .with_broker(Arc::new(InMemoryBrokerClient::new()))
            .with_clock(AtomicClock::arc(TEST_BASE_UNIX))
            .start()
            .await
            .unwrap();
        let core = daemon.core();
        let (attempt_id, cap_id) = (Uuid::new_v4(), Uuid::new_v4());
        let id = attempt_id.to_string();
        let cap = cap_id.to_string();
        core.store.upsert_repo(make_repo("acme/app")).await.unwrap();
        core.store
            .insert_lane(LaneRecord {
                state: LaneState::Running,
                capability_id: Some(cap.clone()),
                ..starting_lane(&id, "acme/app", 42, 1)
            })
            .await
            .unwrap();
        let mut revocations = core.subscribe_revocations();

        let (entered, writer_blocked) = oneshot::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let store = core.store.clone();
        let blocker = tokio::spawn(async move {
            store
                .write_tx(move |_| {
                    let _ = entered.send(());
                    let _ = released.recv();
                    Ok(())
                })
                .await
        });
        writer_blocked.await.unwrap();
        let event = WatchEvent::LaneParkedArmed {
            repo: "acme/app".to_owned(),
            issue: 42,
            attempt_id,
            pr_number: 52,
            ts_unix: TEST_BASE_UNIX,
        };
        let transition = LaneTransition::ParkedArmed {
            pr_number: Some(52),
        };
        {
            let parking = core.commit_event(event, |row, now| {
                core.store
                    .transition_lane_with_event(&id, transition, row, now)
            });
            tokio::pin!(parking);
            tokio::select! {
                biased;
                result = &mut parking => panic!("parking committed while the writer was blocked: {result:?}"),
                () = std::future::ready(()) => {}
            }
        }
        tokio::time::pause();
        tokio::time::sleep(Duration::from_millis(1)).await;
        tokio::time::resume();
        assert!(core.pending_revocations().await.unwrap().is_empty());
        release.send(()).unwrap();
        blocker.await.unwrap().unwrap();

        assert_eq!(revocations.recv().await.unwrap(), cap_id);
        let lane = core.store.get_lane(&id).await.unwrap().unwrap();
        assert_eq!(lane.state, LaneState::ParkedArmed);
        assert!(
            core.store
                .is_capability_revoked(&cap, TEST_BASE_UNIX)
                .await
                .unwrap()
        );
        daemon.shutdown().await.unwrap();
    }

    #[test]
    fn resolves_lane_users_once_and_refuses_unmapped_accounts() {
        let policy = LaneIdentityPolicy::RestrictedUsers {
            primary_user: "primary-lane".to_owned(),
            routed_user: "routed-lane".to_owned(),
            signal_authority: Default::default(),
            wrapper_path: None,
        };
        let founder = 500;
        let primary = 1_001;
        let routed = 1_002;
        use LaneAccount::{Primary, Routed};
        for routed_uid in [Some(routed), None] {
            let mut resolved = Vec::new();
            let uids = LaneUserUids::load(&policy, |name| {
                resolved.push(name.to_owned());
                Ok(match name {
                    "primary-lane" => Some(primary),
                    "routed-lane" => routed_uid,
                    _ => None,
                })
            });
            let cases = [
                (Primary, primary, true),
                (Primary, routed, false),
                (Routed, routed, routed_uid.is_some()),
                (Routed, primary, false),
                (Routed, founder, true),
                (Primary, 1_003, false),
            ];
            for (account, peer, admit) in cases {
                let result = uids.verify_peer(&policy, account, peer, founder);
                assert_eq!(result.is_ok(), admit, "{account:?} {peer}: {result:?}");
                if let Err(err) = result {
                    assert_eq!(err.code, ERR_FORBIDDEN);
                }
            }
            assert_eq!(resolved, ["primary-lane", "routed-lane"]);
        }
    }
}
