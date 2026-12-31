//! Async integration traits and native `foreman-github` adapters for installation token
//! issuance (singleflight-cached across ALL GitHub Apps) and live rate-limit reporting.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
#[cfg(any(test, feature = "test-support"))]
use std::sync::RwLock;
use std::time::Duration;

use chrono::{DateTime, Utc};
use foreman_github::{
    AppRole, AppTokenCache, GitHubClient, GitHubError, InstallationTokenScope,
    RateLimitBucket as GhRateLimitBucket, RateLimitGovernor, TokenCacheKey,
};
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::policy::PermissionLevel;

const QA_APP_SLUG_LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);

/// Heap-allocated `Send` future alias used by dyn-compatible async traits.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Kind of GitHub installation token requested from the broker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, strum::IntoStaticStr)]
pub enum TokenKind {
    #[strum(serialize = "control_plane_token")]
    ControlPlane,
    #[strum(serialize = "lane_token")]
    Lane,
    #[strum(serialize = "reviewer_token")]
    Reviewer,
    #[strum(serialize = "qa_token")]
    Qa,
    #[strum(serialize = "qa_evidence_token")]
    QaEvidenceWrite,
    #[strum(serialize = "qa_evidence_read_token")]
    QaEvidenceRead,
    #[strum(serialize = "workflow_push_token")]
    WorkflowPush,
    #[strum(serialize = "workflow_merge_token")]
    WorkflowMerge,
}

impl TokenKind {
    pub fn as_str(self) -> &'static str {
        self.into()
    }

    /// Maps this broker token kind to its [`foreman_github::AppRole`].
    pub const fn app_role(self) -> AppRole {
        match self {
            Self::ControlPlane => AppRole::Foreman,
            Self::Lane => AppRole::Lane,
            Self::Reviewer => AppRole::Reviewer,
            Self::Qa => AppRole::Qa,
            Self::QaEvidenceWrite | Self::QaEvidenceRead => AppRole::QaEvidence,
            Self::WorkflowPush | Self::WorkflowMerge => AppRole::Workflow,
        }
    }
}

/// Parameters passed to [`TokenIssuer::issue_installation_token`].
pub struct TokenIssueRequest<'a> {
    pub kind: TokenKind,
    pub force_refresh: bool,
    pub rejected_token_sha256: Option<[u8; 32]>,
    pub app_id: u64,
    pub installation_id: u64,
    pub repo: &'a str,
    /// Canonical broker configuration, never supplied by the RPC caller.
    pub product_allowlist: &'a [String],
    pub permissions: &'a BTreeMap<String, PermissionLevel>,
    /// Raw App private key PEM bytes sourced from `mlock`-protected broker memory.
    pub app_pem: &'a [u8],
}

impl std::fmt::Debug for TokenIssueRequest<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenIssueRequest")
            .field("kind", &self.kind)
            .field("app_id", &self.app_id)
            .field("installation_id", &self.installation_id)
            .field("repo", &self.repo)
            .field("permissions", &self.permissions)
            .field("app_pem", &"[REDACTED]")
            .finish()
    }
}

/// Installation token returned by [`TokenIssuer`].
///
/// The token value is wrapped in [`SecretString`] so it is zeroized on drop and redacted from
/// `Debug` output.
#[derive(Debug)]
pub struct IssuedToken {
    pub token: SecretString,
    pub expires_at: DateTime<Utc>,
    pub installation_id: Option<u64>,
    pub cached: bool,
    pub app_slug: Option<String>,
}

/// Errors returned by [`TokenIssuer`] implementations.
///
/// Variants MUST NEVER include raw PEM bytes or installation token values.
#[derive(Debug, Error)]
pub enum TokenIssueError {
    #[error("invalid GitHub App private key")]
    InvalidKey,

    #[error("upstream GitHub token minting failed (status {status:?}): {message}")]
    Upstream {
        status: Option<u16>,
        message: String,
    },

    #[error("repository readiness verification failed: {message}")]
    Readiness { message: String },
}

/// Issues repository-scoped GitHub App installation tokens.
pub trait TokenIssuer: Send + Sync {
    fn issue_installation_token<'a>(
        &'a self,
        req: TokenIssueRequest<'a>,
    ) -> BoxFuture<'a, Result<IssuedToken, TokenIssueError>>;
}

/// Production [`TokenIssuer`] backed by [`foreman_github::GitHubClient`] and singleflight
/// [`foreman_github::AppTokenCache`] for ALL Apps.
#[derive(Debug)]
pub struct GitHubTokenIssuer {
    client: Arc<GitHubClient>,
    cache: AppTokenCache,
}

impl GitHubTokenIssuer {
    /// Creates a new issuer sharing `client`'s HTTP/2 pool, governor, and clock.
    pub fn new(client: Arc<GitHubClient>, refresh_margin: Duration) -> Self {
        let cache = AppTokenCache::new(Arc::clone(&client)).with_refresh_margin(refresh_margin);
        Self { client, cache }
    }

    /// Returns a live [`GovernorRateLimitReporter`] backed by this issuer's GitHub governor.
    pub fn rate_limit_reporter(&self) -> Arc<GovernorRateLimitReporter> {
        Arc::new(GovernorRateLimitReporter::new(Arc::clone(
            self.client.governor(),
        )))
    }

    async fn qa_app_slug(&self, req: &TokenIssueRequest<'_>) -> Option<String> {
        if req.kind != TokenKind::Qa {
            return None;
        }
        let app_id = req.app_id;
        let (reason, status) = match tokio::time::timeout(
            QA_APP_SLUG_LOOKUP_TIMEOUT,
            self.cache.resolve_app_slug(app_id, req.app_pem),
        )
        .await
        {
            Ok(Ok(slug)) => return Some(slug),
            Ok(Err(err)) => ("GitHub request failed", err.status_code()),
            Err(_) => ("lookup timed out", None),
        };
        tracing::warn!(app_id, reason, ?status, "QA App slug lookup failed");
        None
    }
}

impl TokenIssuer for GitHubTokenIssuer {
    fn issue_installation_token<'a>(
        &'a self,
        req: TokenIssueRequest<'a>,
    ) -> BoxFuture<'a, Result<IssuedToken, TokenIssueError>> {
        let Some((owner, repo_name)) = req
            .repo
            .split_once('/')
            .filter(|(_, name)| !name.is_empty())
        else {
            return Box::pin(async {
                Err(TokenIssueError::Readiness {
                    message: "repository slug missing name segment".to_owned(),
                })
            });
        };
        let pem_str = match std::str::from_utf8(req.app_pem) {
            Ok(s) if !s.trim().is_empty() => s,
            _ => return Box::pin(async { Err(TokenIssueError::InvalidKey) }),
        };
        // An issue dependency mutation must resolve both node IDs with the same
        // credential. Only the founder's App may span repos in one installation.
        let repositories = if req.kind == TokenKind::ControlPlane {
            let names: Vec<_> = req
                .product_allowlist
                .iter()
                .filter_map(|slug| slug.split_once('/'))
                .filter_map(|(candidate, name)| (candidate == owner).then_some(name))
                .collect();
            if !names.contains(&repo_name) {
                return Box::pin(async {
                    Err(TokenIssueError::Readiness {
                        message: "target repository outside control-plane scope".to_owned(),
                    })
                });
            }
            names
        } else {
            vec![repo_name]
        };
        let scope = InstallationTokenScope::default()
            .with_repositories(repositories)
            .with_permissions(
                req.permissions
                    .iter()
                    .map(|(k, v)| (k.as_str(), v.as_str())),
            );
        let app_id = req.app_id;
        let installation_id = req.installation_id;

        Box::pin(async move {
            if req.force_refresh {
                let key = TokenCacheKey::new(app_id, installation_id, &scope);
                match req.rejected_token_sha256 {
                    Some(digest) => self.cache.invalidate_if_digest_matches(&key, digest),
                    None => self.cache.invalidate(&key),
                }
            }
            let (minted, cached) = self
                .cache
                .get_token_with_pem_bytes(app_id, pem_str.as_bytes(), installation_id, &scope)
                .await
                .map_err(|err| match err.root_cause() {
                    GitHubError::Jwt(_) => TokenIssueError::InvalidKey,
                    other => TokenIssueError::Upstream {
                        status: other.status_code(),
                        message: other.to_string(),
                    },
                })?;

            let app_slug = self.qa_app_slug(&req).await;
            Ok(IssuedToken {
                token: minted.token,
                expires_at: minted.expires_at,
                installation_id: Some(minted.installation_id),
                cached,
                app_slug,
            })
        })
    }
}

/// Rate-limit bucket snapshot for a single GitHub API resource (`core`, `graphql`, `search`, etc.).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RateLimitBucket {
    pub resource: String,
    pub limit: u64,
    pub remaining: u64,
    pub reset_unix: i64,
}

/// Aggregated GitHub API rate-limit telemetry returned by `broker.rate_limit.snapshot`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RateLimitSnapshot {
    pub collected_at_unix: i64,
    pub buckets: Vec<RateLimitBucket>,
}

/// Reports observed GitHub API rate-limit telemetry to `PeerRole::Founder` callers.
pub trait RateLimitReporter: Send + Sync {
    fn snapshot(&self) -> BoxFuture<'_, Result<RateLimitSnapshot, String>>;
}

/// Live [`RateLimitReporter`] projecting real bucket telemetry from [`RateLimitGovernor`].
#[derive(Debug, Clone)]
pub struct GovernorRateLimitReporter {
    governor: Arc<RateLimitGovernor>,
}

impl GovernorRateLimitReporter {
    pub fn new(governor: Arc<RateLimitGovernor>) -> Self {
        Self { governor }
    }
}

impl RateLimitReporter for GovernorRateLimitReporter {
    fn snapshot(&self) -> BoxFuture<'_, Result<RateLimitSnapshot, String>> {
        let gh_snap = self.governor.snapshot();
        let buckets = gh_snap
            .buckets
            .into_iter()
            .filter_map(|(bucket, b)| {
                if b.limit.is_none() && b.remaining.is_none() && b.requests_allowed == 0 {
                    return None;
                }
                let resource = match bucket {
                    GhRateLimitBucket::Core => "core",
                    GhRateLimitBucket::Graphql => "graphql",
                    GhRateLimitBucket::Search => "search",
                    GhRateLimitBucket::CodeSearch => "code_search",
                    GhRateLimitBucket::AppTokens => "app_tokens",
                }
                .to_owned();
                Some(RateLimitBucket {
                    resource,
                    limit: u64::from(b.limit.unwrap_or(0)),
                    remaining: u64::from(b.remaining.unwrap_or(0)),
                    reset_unix: b.reset_at.map_or(0, |dt| dt.timestamp()),
                })
            })
            .collect();
        let snap = RateLimitSnapshot {
            collected_at_unix: gh_snap.captured_at.timestamp(),
            buckets,
        };
        Box::pin(async move { Ok(snap) })
    }
}

#[cfg(any(test, feature = "test-support"))]
#[derive(Debug)]
pub struct InMemoryRateLimitReporter {
    state: RwLock<RateLimitSnapshot>,
}

#[cfg(any(test, feature = "test-support"))]
impl Default for InMemoryRateLimitReporter {
    fn default() -> Self {
        Self::new(RateLimitSnapshot {
            collected_at_unix: 0,
            buckets: Vec::new(),
        })
    }
}

#[cfg(any(test, feature = "test-support"))]
impl InMemoryRateLimitReporter {
    pub fn new(initial: RateLimitSnapshot) -> Self {
        Self {
            state: RwLock::new(initial),
        }
    }

    pub fn update(&self, snapshot: RateLimitSnapshot) {
        if let Ok(mut guard) = self.state.write() {
            *guard = snapshot;
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
impl RateLimitReporter for InMemoryRateLimitReporter {
    fn snapshot(&self) -> BoxFuture<'_, Result<RateLimitSnapshot, String>> {
        let result = self
            .state
            .read()
            .map(|guard| guard.clone())
            .map_err(|_| "rate-limit store lock poisoned".to_owned());
        Box::pin(async move { result })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};

    use foreman_github::{Clock as GitHubClock, GovernorConfig, auth::token_sha256};
    use foreman_test_support::test_rsa_keypair;
    use secrecy::ExposeSecret;
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    struct TestClock(AtomicI64);
    impl GitHubClock for TestClock {
        fn now(&self) -> DateTime<Utc> {
            DateTime::from_timestamp(self.0.load(Ordering::SeqCst), 0).unwrap()
        }
    }

    async fn issue_lane(
        issuer: &GitHubTokenIssuer,
        app_pem: &[u8],
        force_refresh: bool,
        rejected_token_sha256: Option<[u8; 32]>,
    ) -> IssuedToken {
        let perms = BTreeMap::from([("contents".to_owned(), PermissionLevel::Read)]);
        let allowlist = vec!["vulcancodehq/foreman".to_owned()];
        let req = TokenIssueRequest {
            kind: TokenKind::Lane,
            force_refresh,
            rejected_token_sha256,
            app_id: 101,
            installation_id: 7001,
            repo: "vulcancodehq/foreman",
            product_allowlist: &allowlist,
            permissions: &perms,
            app_pem,
        };
        issuer.issue_installation_token(req).await.unwrap()
    }

    #[tokio::test]
    async fn github_token_issuer_borrows_pem_bytes_in_place_and_refreshes_on_expiry() {
        let mock_gh = MockServer::start().await;
        let pem = test_rsa_keypair().private_pem.expose_secret().to_owned();
        let clock = Arc::new(TestClock(AtomicI64::new(1_750_000_000)));
        let clock_ref = Arc::clone(&clock);
        let mints = Arc::new(AtomicUsize::new(0));
        let mints_ref = Arc::clone(&mints);
        Mock::given(method("POST"))
            .and(path("/app/installations/7001/access_tokens"))
            .respond_with(move |_: &wiremock::Request| {
                let n = mints_ref.fetch_add(1, Ordering::SeqCst) + 1;
                let exp = (clock_ref.now() + chrono::Duration::hours(1)).to_rfc3339();
                ResponseTemplate::new(201).set_body_json(json!({
                    "token": format!("ghs_borrowed_pem_{n}_0123456789abcdef"),
                    "expires_at": exp,
                }))
            })
            .expect(3)
            .mount(&mock_gh)
            .await;

        let gov = GovernorConfig {
            mutation_spacing: Duration::ZERO,
            ..GovernorConfig::default()
        };
        let client = Arc::new(
            GitHubClient::builder()
                .api_base_url(mock_gh.uri())
                .clock(clock.clone())
                .governor_config(gov)
                .build()
                .unwrap(),
        );
        let issuer = GitHubTokenIssuer::new(client, Duration::from_secs(300));

        let first = issue_lane(&issuer, pem.as_bytes(), false, None).await;
        assert!(!first.cached && mints.load(Ordering::SeqCst) == 1);

        let warm = issue_lane(&issuer, b"NOT_AN_RSA_PEM", false, None).await;
        assert!(warm.cached && warm.token.expose_secret() == first.token.expose_secret());
        let stale = issue_lane(&issuer, b"NOT_AN_RSA_PEM", true, Some([0xAA; 32])).await;
        assert!(stale.cached && stale.token.expose_secret() == first.token.expose_secret());

        let digest = token_sha256(&first.token);
        let refreshed = issue_lane(&issuer, pem.as_bytes(), true, Some(digest)).await;
        assert!(
            !refreshed.cached && refreshed.token.expose_secret() != first.token.expose_secret()
        );
        assert_eq!(mints.load(Ordering::SeqCst), 2);

        clock.0.fetch_add(3301, Ordering::SeqCst);
        let expired = issue_lane(&issuer, pem.as_bytes(), false, None).await;
        assert!(
            !expired.cached && expired.token.expose_secret() != refreshed.token.expose_secret()
        );
        assert_eq!(mints.load(Ordering::SeqCst), 3);
    }
}
