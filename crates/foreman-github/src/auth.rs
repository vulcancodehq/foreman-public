//! GitHub App RS256 JWT minting and singleflight installation token caching for all Foreman Apps.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use hashlink::LruCache;
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::{OnceCell, watch};

use crate::client::GitHubClient;
use crate::clock::Clock;
use crate::error::{GitHubError, Result};
use crate::etag::AuthScope;

/// Fingerprint for conditional broker invalidation without sending a bearer back over IPC.
pub fn token_sha256(token: &SecretString) -> [u8; 32] {
    Sha256::digest(token.expose_secret().as_bytes()).into()
}

/// Default proactive refresh margin before an installation token expires (5 minutes).
pub const DEFAULT_REFRESH_MARGIN: Duration = Duration::from_secs(300);

const DEFAULT_TOKEN_CACHE_CAPACITY: usize = 1024;

/// GitHub App JWT clock-skew backdate (`iat = now - 60s`).
pub const JWT_IAT_SKEW_SECS: i64 = 60;

/// GitHub App JWT lifetime (`exp = now + 540s`, safely under GitHub's 10-minute ceiling).
pub const JWT_EXP_LIFETIME_SECS: i64 = 540;

/// Logical Foreman GitHub App role.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppRole {
    Foreman,
    Lane,
    Reviewer,
    Qa,
    QaEvidence,
    Workflow,
    Custom(String),
}

/// Credentials for a GitHub App (App ID + zeroized RSA private key PEM).
#[derive(Clone)]
pub struct AppCredentials {
    pub role: AppRole,
    pub app_id: u64,
    pub private_key_pem: SecretString,
}

impl AppCredentials {
    /// Creates credentials for a GitHub App.
    pub fn new(role: AppRole, app_id: u64, private_key_pem: impl Into<SecretString>) -> Self {
        Self {
            role,
            app_id,
            private_key_pem: private_key_pem.into(),
        }
    }
}

impl fmt::Debug for AppCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AppCredentials")
            .field("role", &self.role)
            .field("app_id", &self.app_id)
            .field("private_key_pem", &"[REDACTED]")
            .finish()
    }
}

/// Standard GitHub App RS256 JWT claims.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppJwtClaims {
    pub iat: i64,
    pub exp: i64,
    pub iss: u64,
}

/// Mints a short-lived RS256 GitHub App JWT using an injected [`Clock`].
///
/// - `iss = app_id`
/// - `iat = now - 60`
/// - `exp = now + 540`
pub fn mint_app_jwt(
    app_id: u64,
    private_key_pem: &SecretString,
    clock: &dyn Clock,
) -> Result<SecretString> {
    mint_app_jwt_bytes(app_id, private_key_pem.expose_secret().as_bytes(), clock)
}

fn mint_app_jwt_bytes(
    app_id: u64,
    private_key_pem: &[u8],
    clock: &dyn Clock,
) -> Result<SecretString> {
    let now = clock.now().timestamp();
    let claims = AppJwtClaims {
        iat: now - JWT_IAT_SKEW_SECS,
        exp: now + JWT_EXP_LIFETIME_SECS,
        iss: app_id,
    };

    let key = EncodingKey::from_rsa_pem(private_key_pem)
        .map_err(|err| GitHubError::Jwt(format!("invalid RSA private key PEM: {err}")))?;

    let token = jsonwebtoken::encode(&Header::new(Algorithm::RS256), &claims, &key)
        .map_err(|err| GitHubError::Jwt(format!("RS256 JWT encoding failed: {err}")))?;

    Ok(SecretString::from(token))
}

#[derive(Deserialize)]
pub(crate) struct AuthenticatedApp {
    pub id: u64,
    pub slug: String,
}

/// Checks the slug syntax used to derive a GitHub App's bot login.
pub fn is_valid_app_slug(slug: &str) -> bool {
    !slug.is_empty() && slug.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Optional repository and permission restrictions when minting an installation token.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InstallationTokenScope {
    pub repositories: Option<Vec<String>>,
    pub permissions: Option<BTreeMap<String, String>>,
}

impl InstallationTokenScope {
    /// Scopes the installation token to specific repository names (without owner prefix, per GitHub API).
    pub fn with_repositories<I, S>(mut self, repos: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.repositories = Some(repos.into_iter().map(Into::into).collect());
        self
    }

    /// Scopes the installation token to specific GitHub App permissions (`"read"` / `"write"`).
    pub fn with_permissions<I, K, V>(mut self, perms: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        self.permissions = Some(
            perms
                .into_iter()
                .map(|(k, v)| (k.into(), v.into()))
                .collect(),
        );
        self
    }

    /// Returns a canonically normalized copy of this scope (sorted, deduplicated, lowercased).
    pub fn normalized(&self) -> Self {
        let repositories = self.repositories.as_ref().map(|repos| {
            let mut normalized: Vec<String> = repos
                .iter()
                .map(|r| r.trim().to_ascii_lowercase())
                .filter(|r| !r.is_empty())
                .collect();
            normalized.sort();
            normalized.dedup();
            normalized
        });

        let permissions = self.permissions.as_ref().map(|perms| {
            perms
                .iter()
                .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_ascii_lowercase()))
                .collect()
        });

        Self {
            repositories,
            permissions,
        }
    }
}

/// Normalized cache key for [`AppTokenCache`]:
/// `(app_id, installation_id, normalized_repos, normalized_permissions)`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TokenCacheKey {
    pub app_id: u64,
    pub installation_id: u64,
    pub repositories: Option<Vec<String>>,
    pub permissions: Option<BTreeMap<String, String>>,
}

impl TokenCacheKey {
    /// Builds a normalized cache key from app ID, installation ID, and scope.
    pub fn new(app_id: u64, installation_id: u64, scope: &InstallationTokenScope) -> Self {
        let normalized = scope.normalized();
        Self {
            app_id,
            installation_id,
            repositories: normalized.repositories,
            permissions: normalized.permissions,
        }
    }
}

/// Minted GitHub App installation access token wrapped in zeroized [`SecretString`].
#[derive(Clone, Deserialize)]
pub struct InstallationToken {
    pub token: SecretString,
    pub expires_at: DateTime<Utc>,
    pub installation_id: u64,
}

impl InstallationToken {
    /// Returns `true` when the token has more than `refresh_margin` remaining before expiration.
    pub fn is_fresh(&self, now: DateTime<Utc>, refresh_margin: Duration) -> bool {
        let margin = chrono::Duration::from_std(refresh_margin)
            .unwrap_or_else(|_| chrono::Duration::seconds(300));
        self.expires_at > now + margin
    }

    /// Derives an opaque SHA-256 [`AuthScope`] for ETag cache isolation without exposing the token.
    pub fn auth_scope(&self) -> AuthScope {
        AuthScope::from_token(&self.token)
    }

    /// Derives the installation-wide [`AuthScope`] for sharing primary/secondary rate-limit quota
    /// across repo-restricted tokens minted for the same installation.
    pub fn quota_scope(&self) -> AuthScope {
        AuthScope::from_installation_id(self.installation_id)
    }
}

impl fmt::Debug for InstallationToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InstallationToken")
            .field("token", &"[REDACTED]")
            .field("expires_at", &self.expires_at)
            .field("installation_id", &self.installation_id)
            .finish()
    }
}

type SharedMintResult = std::result::Result<InstallationToken, Arc<GitHubError>>;

struct CacheState {
    entries: LruCache<TokenCacheKey, InstallationToken>,
    inflight: HashMap<TokenCacheKey, watch::Receiver<Option<SharedMintResult>>>,
    app_slugs: HashMap<u64, Arc<OnceCell<String>>>,
}

struct InFlightGuard {
    state: Arc<Mutex<CacheState>>,
    key: TokenCacheKey,
    armed: bool,
}

impl InFlightGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if self.armed {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.inflight.remove(&self.key);
        }
    }
}

/// Bounded LRU installation token cache shared by all GitHub App roles.
///
/// Concurrent callers requesting the same `(app_id, installation_id, normalized_repos,
/// normalized_permissions)` key share a single in-flight `POST /app/installations/{id}/access_tokens`
/// call and all receive the minted [`SecretString`].
pub struct AppTokenCache {
    client: Arc<GitHubClient>,
    clock: Arc<dyn Clock>,
    refresh_margin: Duration,
    state: Arc<Mutex<CacheState>>,
}

impl fmt::Debug for AppTokenCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("AppTokenCache")
            .field("cached_entries", &guard.entries.len())
            .field("inflight_requests", &guard.inflight.len())
            .field("refresh_margin", &self.refresh_margin)
            .finish()
    }
}

impl AppTokenCache {
    /// Retains up to 1024 installation tokens and shares `client`'s governor and clock.
    pub fn new(client: Arc<GitHubClient>) -> Self {
        Self::with_capacity(client, DEFAULT_TOKEN_CACHE_CAPACITY)
    }

    /// Sets the maximum number of retained tokens. In-flight mints are coalesced separately.
    pub fn with_capacity(client: Arc<GitHubClient>, capacity: usize) -> Self {
        let clock = Arc::clone(client.clock());
        Self {
            client,
            clock,
            refresh_margin: DEFAULT_REFRESH_MARGIN,
            state: Arc::new(Mutex::new(CacheState {
                entries: LruCache::new(capacity),
                inflight: HashMap::new(),
                app_slugs: HashMap::new(),
            })),
        }
    }

    /// Resolves the canonical slug for a JWT-authenticated App, borrowing its PEM bytes.
    /// Successful lookups are shared across installations for the lifetime of the cache.
    pub async fn resolve_app_slug(&self, app_id: u64, pem_bytes: &[u8]) -> Result<String> {
        let cached = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            Arc::clone(state.app_slugs.entry(app_id).or_default())
        };
        cached
            .get_or_try_init(|| async {
                let app = self
                    .client
                    .get_authenticated_app_with_signer(app_id, || {
                        mint_app_jwt_bytes(app_id, pem_bytes, self.clock.as_ref())
                    })
                    .await?;
                if app.id != app_id {
                    return Err(GitHubError::InvalidAppResponse("App ID mismatch"));
                }
                if !is_valid_app_slug(&app.slug) {
                    return Err(GitHubError::InvalidAppResponse("invalid App slug"));
                }
                Ok(app.slug)
            })
            .await
            .cloned()
    }

    /// Overrides the proactive refresh margin (default: 300 seconds before `expires_at`).
    pub fn with_refresh_margin(mut self, margin: Duration) -> Self {
        self.refresh_margin = margin;
        self
    }

    /// Returns a fresh installation token for `(creds, installation_id, scope)`, deduplicating
    /// concurrent misses via singleflight so only one HTTP mint request hits GitHub.
    pub async fn get_token(
        &self,
        creds: &AppCredentials,
        installation_id: u64,
        scope: &InstallationTokenScope,
    ) -> Result<InstallationToken> {
        self.get_token_with_status(creds, installation_id, scope)
            .await
            .map(|(tok, _)| tok)
    }

    /// Like [`Self::get_token`], also returning `true` when served from cache or coalesced onto
    /// an in-flight singleflight mint, and `false` when this call performed a fresh mint.
    pub async fn get_token_with_status(
        &self,
        creds: &AppCredentials,
        installation_id: u64,
        scope: &InstallationTokenScope,
    ) -> Result<(InstallationToken, bool)> {
        self.get_token_with_pem_bytes(
            creds.app_id,
            creds.private_key_pem.expose_secret().as_bytes(),
            installation_id,
            scope,
        )
        .await
    }

    /// Like [`Self::get_token_with_status`], borrowing raw RSA private key PEM bytes directly
    /// (e.g. from `mlock`-protected memory) so neither cache hits nor misses copy the PEM onto
    /// the unlocked heap.
    pub async fn get_token_with_pem_bytes(
        &self,
        app_id: u64,
        pem_bytes: &[u8],
        installation_id: u64,
        scope: &InstallationTokenScope,
    ) -> Result<(InstallationToken, bool)> {
        let key = TokenCacheKey::new(app_id, installation_id, scope);
        let normalized_scope = scope.normalized();

        loop {
            enum Action {
                Hit(InstallationToken),
                Wait(watch::Receiver<Option<SharedMintResult>>),
                Lead(watch::Sender<Option<SharedMintResult>>),
            }

            let action = {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let now = self.clock.now();

                if let Some(cached) = state.entries.get(&key)
                    && cached.is_fresh(now, self.refresh_margin)
                {
                    Action::Hit(cached.clone())
                } else if let Some(rx) = state.inflight.get(&key) {
                    Action::Wait(rx.clone())
                } else {
                    let (tx, rx) = watch::channel(None);
                    state.inflight.insert(key.clone(), rx);
                    Action::Lead(tx)
                }
            };

            match action {
                Action::Hit(token) => return Ok((token, true)),
                Action::Wait(mut rx) => {
                    if let Some(shared) = rx
                        .wait_for(Option::is_some)
                        .await
                        .ok()
                        .and_then(|res| res.clone())
                    {
                        return shared
                            .map(|token| (token, true))
                            .map_err(GitHubError::Shared);
                    }
                }
                Action::Lead(tx) => {
                    let mut inflight_guard = InFlightGuard {
                        state: Arc::clone(&self.state),
                        key: key.clone(),
                        armed: true,
                    };

                    let mint_result = self
                        .client
                        .mint_installation_token_with_signer(
                            app_id,
                            installation_id,
                            &normalized_scope,
                            || mint_app_jwt_bytes(app_id, pem_bytes, self.clock.as_ref()),
                        )
                        .await;

                    let shared = mint_result.map_err(Arc::new);
                    {
                        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                        if let Ok(token) = &shared {
                            state.entries.insert(key.clone(), token.clone());
                        }
                        state.inflight.remove(&key);
                    }
                    inflight_guard.disarm();
                    let _ = tx.send(Some(shared.clone()));
                    return shared
                        .map(|token| (token, false))
                        .map_err(GitHubError::Shared);
                }
            }
        }
    }

    /// Convenience wrapper returning just the zeroized [`SecretString`] bearer token.
    pub async fn get_secret(
        &self,
        creds: &AppCredentials,
        installation_id: u64,
        scope: &InstallationTokenScope,
    ) -> Result<SecretString> {
        Ok(self.get_token(creds, installation_id, scope).await?.token)
    }

    /// Explicitly evicts a cached token (e.g. after receiving `401 Unauthorized`).
    pub fn invalidate(&self, key: &TokenCacheKey) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.entries.remove(key);
    }

    /// Evicts a cached token only if its digest matches `bad_token`, preventing a stale `401`
    /// from evicting a newer refreshed token.
    pub fn invalidate_if_matches(&self, key: &TokenCacheKey, bad_token: &SecretString) {
        self.invalidate_if_digest_matches(key, token_sha256(bad_token));
    }

    /// Compare and evict under one lock, including when sibling repositories share a token.
    pub fn invalidate_if_digest_matches(&self, key: &TokenCacheKey, rejected: [u8; 32]) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(current) = state.entries.peek(key)
            && token_sha256(&current.token) == rejected
        {
            state.entries.remove(key);
        }
    }

    /// Clears all cached tokens.
    pub fn clear(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.entries.clear();
    }

    /// Returns the number of currently cached tokens.
    pub fn cached_len(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .len()
    }
}
