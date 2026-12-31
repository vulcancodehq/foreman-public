//! In-memory capability token lifecycle (mint, `<1ms` revocation, expiry pruning,
//! and bounded paginated revocation listing).

use std::collections::HashMap;
use std::fmt;
use std::sync::RwLock;

pub use foreman_protocol::MAX_CAPABILITY_TTL_SECS;
use foreman_protocol::{
    CapClaims, CapabilityAudience, CapabilityError, CapabilitySecret, LaneAccount,
    WorkflowFileGrant, sign_capability, validate_workflow_grants,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;
use zeroize::ZeroizeOnDrop;

use crate::policy::validate_repo_slug;

/// Default capability token lifetime when `ttl_secs` is omitted (1 hour).
pub const DEFAULT_CAPABILITY_TTL_SECS: i64 = 3600;

/// Also used as the page size when the request omits a limit.
pub const MAX_REVOCATIONS_PAGE_LIMIT: usize = 500;

/// Request parameters for `broker.capability.mint` (Founder only).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MintCapabilityParams {
    #[serde(default = "default_relay_audience")]
    pub aud: CapabilityAudience,
    pub repo: String,
    pub issue: u64,
    pub attempt_id: Uuid,
    pub account: LaneAccount,
    #[serde(default = "default_ttl_secs")]
    pub ttl_secs: i64,
    #[serde(default)]
    pub workflow_grants: Vec<WorkflowFileGrant>,
}

const fn default_relay_audience() -> CapabilityAudience {
    CapabilityAudience::Relay
}

const fn default_ttl_secs() -> i64 {
    DEFAULT_CAPABILITY_TTL_SECS
}

/// Request parameters for `broker.capability.revoke` (Founder only).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RevokeCapabilityParams {
    pub cap_id: Uuid,
    /// Optional explicit expiry timestamp for revoking an untracked `cap_id`; defaults to
    /// the active claim's `exp_unix` or `now_unix + MAX_CAPABILITY_TTL_SECS`.
    #[serde(default)]
    pub exp_unix: Option<i64>,
}

/// Request parameters for `broker.capability.is_revoked` (Relay only).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IsRevokedParams {
    pub cap_id: Uuid,
}

/// Request parameters for paginated `broker.capability.revocations` (Relay only).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RevocationsPageParams {
    #[serde(default)]
    pub cursor: usize,
    #[serde(default = "default_revocations_limit")]
    pub limit: usize,
}

const fn default_revocations_limit() -> usize {
    MAX_REVOCATIONS_PAGE_LIMIT
}

/// Result returned by `broker.capability.mint`.
#[derive(Clone, Serialize, Deserialize, ZeroizeOnDrop)]
pub struct MintedCapability {
    pub token: String,
    #[zeroize(skip)]
    pub claims: CapClaims,
}

impl fmt::Debug for MintedCapability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MintedCapability")
            .field("token", &"[REDACTED]")
            .field("claims", &self.claims)
            .finish()
    }
}

/// Result returned by `broker.capability.revoke`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RevokeResult {
    pub cap_id: Uuid,
    pub revoked: bool,
    pub was_active: bool,
    pub revocation_version: u64,
}

/// One bounded page of active unexpired revoked capability IDs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevocationsPage {
    pub revocation_version: u64,
    pub revocations: Vec<Uuid>,
    pub next_cursor: Option<usize>,
}

/// Errors returned by [`CapabilityRegistry`].
#[derive(Debug, Error)]
pub enum CapabilityRegistryError {
    #[error("invalid capability parameters: {0}")]
    InvalidParams(String),

    #[error("repository {0:?} is not in the broker allowlist")]
    RepoNotAllowed(String),

    #[error("capability signing failed: {0}")]
    Signing(#[from] CapabilityError),

    #[error("capability registry lock poisoned")]
    LockPoisoned,
}

#[derive(Debug, Default)]
struct RegistryState {
    active: HashMap<Uuid, CapClaims>,
    /// Revoked capability IDs mapped to their `exp_unix` so expired entries can be pruned
    /// safely (since `verify_capability` already rejects `now_unix >= exp_unix`).
    revoked: HashMap<Uuid, i64>,
    revocation_version: u64,
}

impl RegistryState {
    fn prune_expired_locked(&mut self, now_unix: i64) {
        self.active.retain(|_, claims| claims.exp_unix > now_unix);
        self.revoked.retain(|_, exp_unix| *exp_unix > now_unix);
    }
}

/// Thread-safe in-memory registry tracking minted and unexpired revoked capability IDs.
#[derive(Debug, Default)]
pub struct CapabilityRegistry {
    state: RwLock<RegistryState>,
}

impl CapabilityRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Mints and registers a signed capability token bound to an allowlisted repository.
    pub fn mint(
        &self,
        secret: &CapabilitySecret,
        params: MintCapabilityParams,
        now_unix: i64,
        is_repo_allowed: impl Fn(&str) -> bool,
    ) -> Result<MintedCapability, CapabilityRegistryError> {
        let normalized_repo =
            validate_repo_slug(&params.repo).map_err(CapabilityRegistryError::InvalidParams)?;
        if !is_repo_allowed(&normalized_repo) {
            return Err(CapabilityRegistryError::RepoNotAllowed(normalized_repo));
        }
        if params.issue == 0 {
            return Err(CapabilityRegistryError::InvalidParams(
                "issue must be >= 1".to_owned(),
            ));
        }
        if params.ttl_secs <= 0 || params.ttl_secs > MAX_CAPABILITY_TTL_SECS {
            return Err(CapabilityRegistryError::InvalidParams(format!(
                "ttl_secs must be between 1 and {MAX_CAPABILITY_TTL_SECS}"
            )));
        }

        validate_workflow_grants(&params.workflow_grants)
            .map_err(|err| CapabilityRegistryError::InvalidParams(err.to_string()))?;

        let exp_unix = now_unix.checked_add(params.ttl_secs).ok_or_else(|| {
            CapabilityRegistryError::InvalidParams("exp_unix overflow".to_owned())
        })?;

        let claims = CapClaims {
            cap_id: Uuid::new_v4(),
            aud: params.aud,
            repo: normalized_repo,
            issue: params.issue,
            attempt_id: params.attempt_id,
            account: params.account,
            exp_unix,
            workflow_grants: params.workflow_grants,
        };
        let minted = MintedCapability {
            token: sign_capability(secret, &claims)?,
            claims,
        };

        let mut guard = self
            .state
            .write()
            .map_err(|_| CapabilityRegistryError::LockPoisoned)?;
        guard.prune_expired_locked(now_unix);
        guard
            .active
            .insert(minted.claims.cap_id, minted.claims.clone());

        Ok(minted)
    }

    /// Marks `cap_id` revoked in-memory in O(1) time, recording its `exp_unix` for automatic
    /// expiry pruning and advancing the revocation version.
    pub fn revoke(
        &self,
        cap_id: Uuid,
        now_unix: i64,
        explicit_exp_unix: Option<i64>,
    ) -> Result<RevokeResult, CapabilityRegistryError> {
        let mut guard = self
            .state
            .write()
            .map_err(|_| CapabilityRegistryError::LockPoisoned)?;
        let active_claims = guard.active.remove(&cap_id);
        let was_active = active_claims
            .as_ref()
            .is_some_and(|c| c.exp_unix > now_unix);
        let exp_unix = active_claims
            .map(|c| c.exp_unix)
            .or(explicit_exp_unix)
            .unwrap_or_else(|| now_unix.saturating_add(MAX_CAPABILITY_TTL_SECS));

        guard.revoked.retain(|_, exp| *exp > now_unix);

        if exp_unix > now_unix {
            match guard.revoked.entry(cap_id) {
                std::collections::hash_map::Entry::Occupied(mut entry) => {
                    let retained = (*entry.get()).max(exp_unix);
                    entry.insert(retained);
                }
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(exp_unix);
                    guard.revocation_version = guard.revocation_version.saturating_add(1);
                }
            }
        }
        guard.active.retain(|_, claims| claims.exp_unix > now_unix);
        Ok(RevokeResult {
            cap_id,
            revoked: true,
            was_active,
            revocation_version: guard.revocation_version,
        })
    }

    /// Returns `true` if `cap_id` is currently revoked and unexpired.
    /// Fails closed (`true`) if the registry lock is poisoned.
    pub fn is_revoked(&self, cap_id: Uuid, now_unix: i64) -> bool {
        self.state
            .read()
            .map(|guard| {
                guard
                    .revoked
                    .get(&cap_id)
                    .is_some_and(|&exp_unix| exp_unix > now_unix)
            })
            .unwrap_or(true)
    }

    /// Returns the current revocation version.
    pub fn revocation_version(&self) -> Result<u64, CapabilityRegistryError> {
        let guard = self
            .state
            .read()
            .map_err(|_| CapabilityRegistryError::LockPoisoned)?;
        Ok(guard.revocation_version)
    }

    /// Prunes expired revocations and returns a bounded page of unexpired revoked capability IDs.
    pub fn revocations_page(
        &self,
        cursor: usize,
        limit: usize,
        now_unix: i64,
    ) -> Result<RevocationsPage, CapabilityRegistryError> {
        let bounded_limit = limit.clamp(1, MAX_REVOCATIONS_PAGE_LIMIT);
        let mut guard = self
            .state
            .write()
            .map_err(|_| CapabilityRegistryError::LockPoisoned)?;
        guard.prune_expired_locked(now_unix);

        let mut ids: Vec<Uuid> = guard.revoked.keys().copied().collect();
        ids.sort_unstable();

        let total = ids.len();
        if cursor >= total {
            return Ok(RevocationsPage {
                revocation_version: guard.revocation_version,
                revocations: Vec::new(),
                next_cursor: None,
            });
        }

        let end = cursor.saturating_add(bounded_limit).min(total);
        let page = ids[cursor..end].to_vec();
        let next_cursor = (end < total).then_some(end);

        Ok(RevocationsPage {
            revocation_version: guard.revocation_version,
            revocations: page,
            next_cursor,
        })
    }

    /// Removes expired entries from both active and revoked tracking tables.
    pub fn prune_expired(&self, now_unix: i64) {
        if let Ok(mut guard) = self.state.write() {
            guard.prune_expired_locked(now_unix);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capability_debug_redacts_minted_token() {
        const TOKEN: &str = "fixture-minted-capability";
        let minted = MintedCapability {
            token: TOKEN.to_owned(),
            claims: CapClaims {
                cap_id: Uuid::nil(),
                aud: CapabilityAudience::Relay,
                repo: "example/repo".to_owned(),
                issue: 1,
                attempt_id: Uuid::nil(),
                account: LaneAccount::Primary,
                exp_unix: 3600,
                workflow_grants: Vec::new(),
            },
        };
        let debug = format!("{minted:?}");
        assert!(debug.contains("[REDACTED]"));
        assert!(!debug.contains(TOKEN));
    }
}
