//! Fail-closed verification of lane capabilities whose signing key belongs to `foreman-brokerd`.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use foreman_protocol::{
    CapClaims, CapabilityError, CapabilitySecret, ERR_BROKER_ERROR, ERR_CAPABILITY_REVOKED,
    ERR_UNAUTHORIZED_CAPABILITY, ExpectedBinding, LaneAccount, MAX_CAPABILITY_TTL_SECS, PeerRole,
    RpcError, verify_capability,
};
use serde::Deserialize;
use uuid::Uuid;

use crate::{BoxFuture, Clock, IpcError};

/// Verification key, broker generation and revocations read from `foreman-brokerd`.
#[derive(Debug)]
pub struct CapabilitySyncState {
    pub generation: Uuid,
    pub secret: CapabilitySecret,
    pub revoked_cap_ids: Vec<Uuid>,
}

/// Answer to `broker.capability.is_revoked`, with the generation of the broker that gave it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct RevocationCheck {
    pub generation: Uuid,
    pub revoked: bool,
}

/// The broker operations that capability verification needs.
pub trait CapabilityBroker: Send + Sync {
    fn sync_capability_state(&self) -> BoxFuture<'_, Result<CapabilitySyncState, IpcError>>;

    fn is_revoked(&self, cap_id: Uuid) -> BoxFuture<'_, Result<RevocationCheck, IpcError>>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevocationPolicy {
    /// Ask the broker on every verification, and refuse the capability if it does not answer.
    AskBroker,
    /// Trust the key and revocations of the last explicit sync.
    LastSync,
}

/// The lane account that kernel peer credentials prove, or `None` for a role that is not a lane.
pub const fn lane_account_for_role(role: Option<PeerRole>) -> Option<LaneAccount> {
    match role {
        Some(PeerRole::LanePrimary) => Some(LaneAccount::Primary),
        Some(PeerRole::LaneRouted) => Some(LaneAccount::Routed),
        _ => None,
    }
}

#[derive(Clone)]
struct VerificationKey {
    generation: Option<Uuid>,
    secret: CapabilitySecret,
}

#[derive(Default)]
struct VerifierState {
    key: Option<VerificationKey>,
    revoked: HashMap<Uuid, i64>,
}

impl VerifierState {
    fn prune_expired(&mut self, now_unix: i64) {
        self.revoked.retain(|_, exp_unix| *exp_unix > now_unix);
    }
}

/// Verifies capabilities against the broker's current key and revocations.
pub struct CapabilityVerifier {
    broker: Arc<dyn CapabilityBroker>,
    clock: Arc<dyn Clock>,
    policy: RevocationPolicy,
    state: RwLock<VerifierState>,
}

impl CapabilityVerifier {
    pub fn new(
        broker: Arc<dyn CapabilityBroker>,
        clock: Arc<dyn Clock>,
        policy: RevocationPolicy,
    ) -> Self {
        Self {
            broker,
            clock,
            policy,
            state: RwLock::default(),
        }
    }

    /// Starts from a known key instead of the one that the first verification would sync.
    pub fn with_key(self, secret: CapabilitySecret, generation: Option<Uuid>) -> Self {
        Self {
            state: RwLock::new(VerifierState {
                key: Some(VerificationKey { generation, secret }),
                revoked: HashMap::new(),
            }),
            ..self
        }
    }

    pub fn has_key(&self) -> bool {
        self.state.read().is_ok_and(|state| state.key.is_some())
    }

    /// The generation of the broker that supplied the key, if known.
    pub fn broker_generation(&self) -> Option<Uuid> {
        let state = self.state.read().ok()?;
        state.key.as_ref()?.generation
    }

    pub fn revoked_len(&self) -> usize {
        self.state.read().map_or(0, |state| state.revoked.len())
    }

    /// Replaces the key and revocations with the broker's, and returns the broker's generation.
    pub async fn sync(&self) -> Result<Uuid, IpcError> {
        self.sync_key().await.map(|(generation, _)| generation)
    }

    async fn sync_key(&self) -> Result<(Uuid, VerificationKey), IpcError> {
        let synced = self.broker.sync_capability_state().await?;
        let generation = synced.generation;
        let key = VerificationKey {
            generation: Some(generation),
            secret: synced.secret,
        };
        let now_unix = self.clock.now_unix();
        let default_exp = now_unix.saturating_add(MAX_CAPABILITY_TTL_SECS);
        let restarted = {
            let mut state = self.state.write().map_err(|_| {
                IpcError::MalformedResponse("capability state lock poisoned".to_owned())
            })?;
            let previous = state.key.replace(key.clone());
            let restarted = previous.and_then(|key| key.generation) != Some(generation);
            if restarted {
                state.revoked.clear();
            } else {
                state.prune_expired(now_unix);
            }
            for cap_id in synced.revoked_cap_ids {
                state.revoked.entry(cap_id).or_insert(default_exp);
            }
            restarted
        };
        if restarted {
            tracing::info!(%generation, "synced capability key for broker generation");
        }
        Ok((generation, key))
    }

    /// Refuses `cap_id` from now until `exp_unix` without asking the broker.
    pub fn revoke_local(&self, cap_id: Uuid, exp_unix: i64) {
        let now_unix = self.clock.now_unix();
        if let Ok(mut state) = self.state.write() {
            state.prune_expired(now_unix);
            if exp_unix > now_unix {
                state
                    .revoked
                    .entry(cap_id)
                    .and_modify(|current| *current = (*current).max(exp_unix))
                    .or_insert(exp_unix);
            }
        }
    }

    /// Returns the claims of an authentic, unexpired and unrevoked `token` that matches `binding`.
    ///
    /// Errors carry `unauthorized_capability`, `capability_revoked`, or `broker_error` when the
    /// broker cannot confirm the key or the revocation status.
    pub async fn verify(
        &self,
        token: &str,
        binding: ExpectedBinding<'_>,
    ) -> Result<CapClaims, RpcError> {
        if token.trim().is_empty() {
            return Err(unauthorized("missing capability token"));
        }
        let (key, claims) = self.verify_signature(token, binding).await?;
        match self.policy {
            RevocationPolicy::LastSync => Ok(claims),
            RevocationPolicy::AskBroker => {
                self.verify_unrevoked(token, binding, (key.generation, claims))
                    .await
            }
        }
    }

    async fn verify_signature(
        &self,
        token: &str,
        binding: ExpectedBinding<'_>,
    ) -> Result<(VerificationKey, CapClaims), RpcError> {
        let ask_broker = self.policy == RevocationPolicy::AskBroker;
        let known = self.current_key()?;
        let previous = known.as_ref().map(|key| key.generation);
        if let Some(key) = known {
            match self.verify_with(&key, token, binding) {
                Ok(claims) => return Ok((key, claims)),
                Err(CapabilityError::InvalidSignature) if ask_broker => {}
                Err(error) => return Err(refusal(&error)),
            }
        } else if !ask_broker {
            return Err(unauthorized("capability secret is not initialized"));
        }

        let (generation, key) = self.resync().await?;
        if previous == Some(Some(generation)) {
            return Err(refusal(&CapabilityError::InvalidSignature));
        }
        let claims = self
            .verify_with(&key, token, binding)
            .map_err(|error| refusal(&error))?;
        Ok((key, claims))
    }

    async fn verify_unrevoked(
        &self,
        token: &str,
        binding: ExpectedBinding<'_>,
        (generation, mut claims): (Option<Uuid>, CapClaims),
    ) -> Result<CapClaims, RpcError> {
        let mut check = self.ask_revoked(claims.cap_id).await?;
        if generation != Some(check.generation) {
            let (synced, key) = self.resync().await?;
            claims = self
                .verify_with(&key, token, binding)
                .map_err(|error| refusal(&error))?;
            check = self.ask_revoked(claims.cap_id).await?;
            if check.generation != synced {
                return Err(unauthorized(
                    "broker generation changed during capability verification",
                ));
            }
        }
        if check.revoked {
            self.revoke_local(claims.cap_id, claims.exp_unix);
            return Err(refusal(&CapabilityError::Revoked {
                cap_id: claims.cap_id,
            }));
        }
        Ok(claims)
    }

    async fn resync(&self) -> Result<(Uuid, VerificationKey), RpcError> {
        self.sync_key().await.map_err(|error| {
            tracing::error!(%error, "capability key sync failed; failing closed");
            RpcError::new(
                ERR_BROKER_ERROR,
                "unable to sync the capability key from the broker",
            )
        })
    }

    async fn ask_revoked(&self, cap_id: Uuid) -> Result<RevocationCheck, RpcError> {
        self.broker.is_revoked(cap_id).await.map_err(|error| {
            tracing::error!(%error, "broker revocation check failed; failing closed");
            RpcError::new(
                ERR_BROKER_ERROR,
                "unable to verify capability revocation status with the broker",
            )
        })
    }

    fn current_key(&self) -> Result<Option<VerificationKey>, RpcError> {
        self.state
            .read()
            .map(|state| state.key.clone())
            .map_err(|_| unauthorized("capability state lock poisoned"))
    }

    fn verify_with(
        &self,
        key: &VerificationKey,
        token: &str,
        binding: ExpectedBinding<'_>,
    ) -> Result<CapClaims, CapabilityError> {
        let now_unix = self.clock.now_unix();
        verify_capability(&key.secret, token, now_unix, binding, |cap_id| {
            self.state.read().map_or(true, |state| {
                state
                    .revoked
                    .get(&cap_id)
                    .is_some_and(|&exp| exp > now_unix)
            })
        })
    }
}

fn unauthorized(message: &str) -> RpcError {
    RpcError::new(ERR_UNAUTHORIZED_CAPABILITY, message)
}

fn refusal(error: &CapabilityError) -> RpcError {
    let code = match error {
        CapabilityError::Revoked { .. } => ERR_CAPABILITY_REVOKED,
        _ => ERR_UNAUTHORIZED_CAPABILITY,
    };
    RpcError::new(code, error.to_string())
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicI64, Ordering};

    use foreman_protocol::{CapabilityAudience, sign_capability};

    use super::*;

    const NOW: i64 = 1_750_000_000;
    const REPO: &str = "acme/app";

    struct TestClock(AtomicI64);

    impl Clock for TestClock {
        fn now_unix(&self) -> i64 {
            self.0.load(Ordering::SeqCst)
        }
    }

    #[derive(Clone, Copy)]
    struct Boot {
        generation: Uuid,
        key: [u8; 32],
    }

    impl Boot {
        fn new(key: u8) -> Self {
            Self {
                generation: Uuid::new_v4(),
                key: [key; 32],
            }
        }

        fn mint(self, exp_unix: i64) -> (String, Uuid) {
            let claims = CapClaims {
                cap_id: Uuid::new_v4(),
                aud: CapabilityAudience::Relay,
                repo: REPO.to_owned(),
                issue: 12,
                attempt_id: Uuid::nil(),
                account: LaneAccount::Primary,
                exp_unix,
                workflow_grants: Vec::new(),
            };
            let token = sign_capability(&CapabilitySecret::new(self.key), &claims).unwrap();
            (token, claims.cap_id)
        }
    }

    type SyncAnswer = Option<Boot>;
    type RevocationAnswer = Option<(Boot, bool)>;

    struct ScriptedBroker {
        syncs: Mutex<VecDeque<SyncAnswer>>,
        checks: Mutex<VecDeque<RevocationAnswer>>,
    }

    fn unreachable_broker() -> IpcError {
        IpcError::Io(std::io::ErrorKind::ConnectionRefused.into())
    }

    impl CapabilityBroker for ScriptedBroker {
        fn sync_capability_state(&self) -> BoxFuture<'_, Result<CapabilitySyncState, IpcError>> {
            let next = self.syncs.lock().unwrap().pop_front();
            Box::pin(std::future::ready(
                next.expect("unexpected sync")
                    .map(|boot| CapabilitySyncState {
                        generation: boot.generation,
                        secret: CapabilitySecret::new(boot.key),
                        revoked_cap_ids: Vec::new(),
                    })
                    .ok_or_else(unreachable_broker),
            ))
        }

        fn is_revoked(&self, _: Uuid) -> BoxFuture<'_, Result<RevocationCheck, IpcError>> {
            let next = self.checks.lock().unwrap().pop_front();
            Box::pin(std::future::ready(
                next.expect("unexpected revocation check")
                    .map(|(boot, revoked)| RevocationCheck {
                        generation: boot.generation,
                        revoked,
                    })
                    .ok_or_else(unreachable_broker),
            ))
        }
    }

    fn verifier(
        policy: RevocationPolicy,
        key: Option<Boot>,
        syncs: Vec<SyncAnswer>,
        checks: Vec<RevocationAnswer>,
    ) -> (CapabilityVerifier, Arc<ScriptedBroker>, Arc<TestClock>) {
        let broker = Arc::new(ScriptedBroker {
            syncs: Mutex::new(syncs.into()),
            checks: Mutex::new(checks.into()),
        });
        let clock = Arc::new(TestClock(AtomicI64::new(NOW)));
        let mut verifier = CapabilityVerifier::new(broker.clone(), clock.clone(), policy);
        if let Some(boot) = key {
            verifier = verifier.with_key(CapabilitySecret::new(boot.key), Some(boot.generation));
        }
        (verifier, broker, clock)
    }

    const LANE: ExpectedBinding<'static> = ExpectedBinding::Repo {
        aud: CapabilityAudience::Relay,
        repo: "Acme/App",
        account: LaneAccount::Primary,
    };

    #[tokio::test]
    async fn verification_follows_the_broker_generation_and_fails_closed() {
        let (old, new, third) = (Boot::new(1), Boot::new(2), Boot::new(3));
        let ok = |boot| Some((boot, false));
        let revoked = |boot| Some((boot, true));
        type Script = (Vec<SyncAnswer>, Vec<RevocationAnswer>);
        type Case = (
            &'static str,
            Option<Boot>,
            Boot,
            Script,
            Option<&'static str>,
        );
        let cases: Vec<Case> = vec![
            ("known key", Some(old), old, (vec![], vec![ok(old)]), None),
            (
                "first use syncs the key",
                None,
                old,
                (vec![Some(old)], vec![ok(old)]),
                None,
            ),
            (
                "first sync fails",
                None,
                old,
                (vec![None], vec![]),
                Some(ERR_BROKER_ERROR),
            ),
            (
                "token of a restarted broker",
                Some(old),
                new,
                (vec![Some(new)], vec![ok(new)]),
                None,
            ),
            (
                "forged token under the current generation",
                Some(old),
                new,
                (vec![Some(old)], vec![]),
                Some(ERR_UNAUTHORIZED_CAPABILITY),
            ),
            (
                "re-sync after a bad signature fails",
                Some(old),
                new,
                (vec![None], vec![]),
                Some(ERR_BROKER_ERROR),
            ),
            (
                "revocation check fails",
                Some(old),
                old,
                (vec![], vec![None]),
                Some(ERR_BROKER_ERROR),
            ),
            (
                "revoked",
                Some(old),
                old,
                (vec![], vec![revoked(old)]),
                Some(ERR_CAPABILITY_REVOKED),
            ),
            (
                "broker restart retires the token's key",
                Some(old),
                old,
                (vec![Some(new)], vec![ok(new)]),
                Some(ERR_UNAUTHORIZED_CAPABILITY),
            ),
            (
                "re-sync after a restart fails",
                Some(old),
                old,
                (vec![None], vec![ok(new)]),
                Some(ERR_BROKER_ERROR),
            ),
            (
                "restart that kept the key still rechecks revocation",
                Some(old),
                old,
                (
                    vec![Some(Boot {
                        key: old.key,
                        ..new
                    })],
                    vec![ok(new), revoked(new)],
                ),
                Some(ERR_CAPABILITY_REVOKED),
            ),
            (
                "second restart during the recheck",
                Some(old),
                old,
                (
                    vec![Some(Boot {
                        key: old.key,
                        ..new
                    })],
                    vec![ok(new), ok(third)],
                ),
                Some(ERR_UNAUTHORIZED_CAPABILITY),
            ),
        ];
        for (name, key, signer, (syncs, checks), refusal) in cases {
            let (verifier, broker, _) = verifier(RevocationPolicy::AskBroker, key, syncs, checks);
            let (token, cap_id) = signer.mint(NOW + 60);
            let result = verifier.verify(&token, LANE).await;
            match refusal {
                None => assert_eq!(result.unwrap().cap_id, cap_id, "{name}"),
                Some(code) => assert_eq!(result.unwrap_err().code, code, "{name}"),
            }
            assert!(
                broker.syncs.lock().unwrap().is_empty(),
                "{name}: syncs left"
            );
            assert!(
                broker.checks.lock().unwrap().is_empty(),
                "{name}: checks left"
            );
        }
    }

    #[tokio::test]
    async fn local_refusals_never_ask_the_broker() {
        let boot = Boot::new(1);
        let (verifier, _, clock) = verifier(
            RevocationPolicy::AskBroker,
            Some(boot),
            vec![],
            vec![Some((boot, true))],
        );
        let (revoked, _) = boot.mint(NOW + 60);
        let (expiring, _) = boot.mint(NOW + 10);
        let account = LaneAccount::Routed;
        let aud = CapabilityAudience::Relay;
        let code =
            async |token: &str, binding| verifier.verify(token, binding).await.unwrap_err().code;

        assert_eq!(code(&revoked, LANE).await, ERR_CAPABILITY_REVOKED);
        assert_eq!(code(&revoked, LANE).await, ERR_CAPABILITY_REVOKED);
        for (token, binding) in [
            ("", LANE),
            (" ", LANE),
            ("v1.a", LANE),
            (&expiring, ExpectedBinding::Peer { aud, account }),
            (
                &expiring,
                ExpectedBinding::Repo {
                    aud,
                    repo: "acme/other",
                    account: LaneAccount::Primary,
                },
            ),
        ] {
            assert_eq!(
                code(token, binding).await,
                ERR_UNAUTHORIZED_CAPABILITY,
                "{token:?}"
            );
        }
        clock.0.store(NOW + 10, Ordering::SeqCst);
        assert_eq!(code(&expiring, LANE).await, ERR_UNAUTHORIZED_CAPABILITY);
    }

    #[tokio::test]
    async fn last_sync_policy_never_syncs_by_itself() {
        let (known, other) = (Boot::new(1), Boot::new(2));
        let (token, _) = known.mint(NOW + 60);
        let (forged, _) = other.mint(NOW + 60);
        let policy = RevocationPolicy::LastSync;
        let (keyed, ..) = verifier(policy, Some(known), vec![], vec![]);
        assert!(keyed.verify(&token, LANE).await.is_ok());
        let (keyless, ..) = verifier(policy, None, vec![], vec![]);
        for refused in [
            keyed.verify(&forged, LANE).await,
            keyless.verify(&token, LANE).await,
        ] {
            assert_eq!(refused.unwrap_err().code, ERR_UNAUTHORIZED_CAPABILITY);
        }
    }
}
