//! Pure native HTTP/2 GitHub REST and GraphQL client (zero `gh` subprocesses).

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as BASE64_URL_SAFE_NO_PAD;
use chrono::{DateTime, Utc};
use hashlink::LruCache;
use http::header::{
    ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderName, HeaderValue, IF_NONE_MATCH, LINK, LOCATION,
    USER_AGENT,
};
use http::{HeaderMap, Method, StatusCode};
use secrecy::{ExposeSecret, SecretString};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tracing::{debug, warn};
use url::Url;
use zeroize::{Zeroize, Zeroizing};

use crate::auth::{AuthenticatedApp, InstallationToken, InstallationTokenScope};
use crate::clock::{Clock, Sleeper, SystemClock, TokioSleeper};
use crate::commit::{
    CreateCommitInput, create_commit_on_branch, create_commit_on_branch_with_options,
};
use crate::error::{GitHubError, GraphQlErrorItem, RateLimitReason, Result};
use crate::etag::{
    AuthScope, CacheOutcome, DEFAULT_ETAG_MAX_BYTES, DEFAULT_ETAG_MAX_ENTRIES, EtagCache,
    EtagCacheKey,
};
use crate::governor::{
    GovernorConfig, Priority, RateLimitBucket, RateLimitGovernor, RateLimitSnapshot, parse_header,
};
use crate::pagination::next_link;

/// Default GitHub REST API base URL.
pub const DEFAULT_API_BASE_URL: &str = "https://api.github.com";

/// GitHub REST API version header value (`X-GitHub-Api-Version`).
pub const DEFAULT_API_VERSION: &str = "2022-11-28";

/// Default `User-Agent` header identifying Foreman's native client.
pub const DEFAULT_USER_AGENT: &str = concat!("foreman-github/", env!("CARGO_PKG_VERSION"));

/// Default maximum same-origin HTTP redirect hops followed per request.
pub const DEFAULT_MAX_REDIRECTS: usize = 5;

/// Default maximum tracked `token -> installation` quota scope mappings on [`GitHubClient`].
pub const DEFAULT_TOKEN_QUOTA_SCOPE_CAPACITY: usize = 1024;

/// Default maximum HTTP response body size buffered by [`GitHubClient`] (32 MiB).
pub const DEFAULT_MAX_RESPONSE_BYTES: usize = 32 * 1024 * 1024;

const API_VERSION_HEADER: HeaderName = HeaderName::from_static("x-github-api-version");
const ACCEPT_GITHUB_JSON: &str = "application/vnd.github+json";
const CONTENT_TYPE_JSON: &str = "application/json";

/// Derives the default GraphQL endpoint URL from a REST `api_base_url`.
///
/// - GitHub Enterprise REST bases ending in `/api/v3` map to `{prefix}/api/graphql`.
/// - All other bases (including `https://api.github.com`) map to `{base}/graphql`.
pub fn derive_graphql_url(api_base_url: &Url) -> Url {
    let mut url = api_base_url.clone();
    url.set_query(None);
    url.set_fragment(None);
    let trimmed = url.path().trim_end_matches('/');
    if let Some(prefix) = trimmed.strip_suffix("/api/v3") {
        url.set_path(&format!("{prefix}/api/graphql"));
    } else if trimmed.is_empty() {
        url.set_path("/graphql");
    } else {
        url.set_path(&format!("{trimmed}/graphql"));
    }
    url
}

/// Configuration for [`GitHubClient`].
#[derive(Debug, Clone)]
pub struct GitHubClientConfig {
    pub api_base_url: Url,
    pub graphql_url: Option<Url>,
    pub user_agent: String,
    pub api_version: String,
    pub request_timeout: Duration,
    pub connect_timeout: Duration,
    pub max_redirects: usize,
    pub max_response_bytes: usize,
    pub etag_cache_max_entries: usize,
    pub etag_cache_max_bytes: usize,
    pub governor: GovernorConfig,
}

impl Default for GitHubClientConfig {
    fn default() -> Self {
        let Ok(api_base_url) = Url::parse(DEFAULT_API_BASE_URL) else {
            unreachable!("the built-in GitHub API endpoint is a valid URL");
        };
        Self {
            api_base_url,
            graphql_url: None,
            user_agent: DEFAULT_USER_AGENT.to_owned(),
            api_version: DEFAULT_API_VERSION.to_owned(),
            request_timeout: Duration::from_secs(30),
            connect_timeout: Duration::from_secs(10),
            max_redirects: DEFAULT_MAX_REDIRECTS,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            etag_cache_max_entries: DEFAULT_ETAG_MAX_ENTRIES,
            etag_cache_max_bytes: DEFAULT_ETAG_MAX_BYTES,
            governor: GovernorConfig::default(),
        }
    }
}

/// Builder for [`GitHubClient`] supporting injectable `api_base_url`, `graphql_url`,
/// [`Clock`], and [`Sleeper`].
pub struct GitHubClientBuilder {
    config: GitHubClientConfig,
    base_url_override: Option<String>,
    graphql_url_override: Option<String>,
    clock: Arc<dyn Clock>,
    sleeper: Arc<dyn Sleeper>,
}

impl Default for GitHubClientBuilder {
    fn default() -> Self {
        Self {
            config: GitHubClientConfig::default(),
            base_url_override: None,
            graphql_url_override: None,
            clock: Arc::new(SystemClock),
            sleeper: Arc::new(TokioSleeper),
        }
    }
}

impl GitHubClientBuilder {
    /// Sets a custom REST API base URL (e.g. a `wiremock` URI or GitHub Enterprise `/api/v3` URL).
    pub fn api_base_url(mut self, url: impl Into<String>) -> Self {
        self.base_url_override = Some(url.into());
        self
    }

    /// Sets an explicit GraphQL endpoint URL instead of deriving it from `api_base_url`.
    pub fn graphql_url(mut self, url: impl Into<String>) -> Self {
        self.graphql_url_override = Some(url.into());
        self
    }

    /// Sets the `User-Agent` header value.
    pub fn user_agent(mut self, user_agent: impl Into<String>) -> Self {
        self.config.user_agent = user_agent.into();
        self
    }

    /// Sets the `X-GitHub-Api-Version` header value.
    pub fn api_version(mut self, version: impl Into<String>) -> Self {
        self.config.api_version = version.into();
        self
    }

    /// Sets the total per-request timeout.
    pub fn request_timeout(mut self, timeout: Duration) -> Self {
        self.config.request_timeout = timeout;
        self
    }

    /// Sets the TCP/TLS connect timeout.
    pub fn connect_timeout(mut self, timeout: Duration) -> Self {
        self.config.connect_timeout = timeout;
        self
    }

    /// Sets the maximum number of same-origin redirects followed per request.
    pub fn max_redirects(mut self, max_redirects: usize) -> Self {
        self.config.max_redirects = max_redirects;
        self
    }

    /// Sets the maximum response body size buffered per HTTP response (default 32 MiB).
    pub fn max_response_bytes(mut self, max_bytes: usize) -> Self {
        self.config.max_response_bytes = max_bytes;
        self
    }

    /// Sets the bounded LRU ETag cache limits.
    pub fn etag_cache_capacity(mut self, max_entries: usize, max_bytes: usize) -> Self {
        self.config.etag_cache_max_entries = max_entries;
        self.config.etag_cache_max_bytes = max_bytes;
        self
    }

    /// Configures the primary/secondary rate-limit governor.
    pub fn governor_config(mut self, governor: GovernorConfig) -> Self {
        self.config.governor = governor;
        self
    }

    /// Injects a deterministic [`Clock`].
    pub fn clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Injects a deterministic [`Sleeper`].
    pub fn sleeper(mut self, sleeper: Arc<dyn Sleeper>) -> Self {
        self.sleeper = sleeper;
        self
    }

    /// Builds the [`GitHubClient`].
    pub fn build(mut self) -> Result<GitHubClient> {
        if let Some(raw_url) = self.base_url_override {
            let parsed = Url::parse(&raw_url).map_err(|err| {
                GitHubError::InvalidConfig(format!("invalid api_base_url: {err}"))
            })?;
            self.config.api_base_url = parsed;
        }
        if let Some(raw_gql) = self.graphql_url_override {
            let parsed = Url::parse(&raw_gql)
                .map_err(|err| GitHubError::InvalidConfig(format!("invalid graphql_url: {err}")))?;
            self.config.graphql_url = Some(parsed);
        }
        GitHubClient::with_deps(self.config, self.clock, self.sleeper)
    }
}

/// Per-request priority, rate-limit bucket, ETag auth-scope, and quota-scope options.
#[derive(Debug, Clone, Default)]
pub struct RequestOptions {
    pub priority: Option<Priority>,
    pub bucket: Option<RateLimitBucket>,
    /// Explicit cache isolation scope for [`EtagCache`]. Defaults to the exact bearer token's
    /// SHA-256 digest (`AuthScope::from_token`).
    pub auth_scope: Option<AuthScope>,
    /// Explicit rate-limit quota & secondary-backoff identity (e.g.
    /// [`AuthScope::from_installation_id`]). When set, primary quota and secondary backoff are
    /// tracked under `quota_scope` while [`EtagCache`] remains strictly isolated by the bearer
    /// token digest so repo-restricted tokens never cross-contaminate cached responses.
    pub quota_scope: Option<AuthScope>,
}

impl RequestOptions {
    /// Creates options with an explicit [`Priority`].
    pub fn with_priority(priority: Priority) -> Self {
        Self {
            priority: Some(priority),
            ..Self::default()
        }
    }

    /// Sets the explicit rate-limit bucket instead of inferring it from the request path.
    pub fn bucket(mut self, bucket: RateLimitBucket) -> Self {
        self.bucket = Some(bucket);
        self
    }

    /// Overrides the derived SHA-256 token [`AuthScope`] for ETag caching (and rate-limit quota
    /// when `quota_scope` is unset).
    pub fn auth_scope(mut self, scope: AuthScope) -> Self {
        self.auth_scope = Some(scope);
        self
    }

    /// Sets the governor's quota & secondary-backoff scope (e.g.
    /// [`AuthScope::from_installation_id`]) independently of [`EtagCache`] token isolation.
    pub fn quota_scope(mut self, scope: AuthScope) -> Self {
        self.quota_scope = Some(scope);
        self
    }

    fn effective_priority(&self) -> Priority {
        self.priority.unwrap_or(Priority::Normal)
    }

    fn effective_etag_scope(&self, token: &SecretString) -> AuthScope {
        self.auth_scope
            .clone()
            .unwrap_or_else(|| AuthScope::from_token(token))
    }
}

pub struct PaginatedGetRequest<'a> {
    pub base_path: &'a str,
    pub per_page: usize,
    pub max_pages: usize,
    pub options: RequestOptions,
}

struct RequestQuota<'a> {
    scope: &'a AuthScope,
    bucket: RateLimitBucket,
    priority: Priority,
}

struct RestRequest<'a, B: ?Sized> {
    method: Method,
    path: &'a str,
    body: Option<&'a B>,
    extra_headers: Option<&'a HeaderMap>,
    response_limit: Option<usize>,
}

impl<'a, B: ?Sized> RestRequest<'a, B> {
    fn new(method: Method, path: &'a str, body: Option<&'a B>) -> Self {
        Self {
            method,
            path,
            body,
            extra_headers: None,
            response_limit: None,
        }
    }
}

#[derive(Serialize)]
struct GraphQlRequest<'a, V: Serialize> {
    query: &'a str,
    variables: &'a V,
}

struct GovernedRequest<'a> {
    method: Method,
    url: Url,
    expected_base: &'a Url,
    relative_path: &'a str,
    quota: RequestQuota<'a>,
    is_mutation: bool,
    body_bytes: Option<&'a [u8]>,
    extra_headers: Option<&'a HeaderMap>,
    response_limit: Option<usize>,
    allow_not_modified: bool,
}

impl<'a> GovernedRequest<'a> {
    fn new(
        method: Method,
        url: Url,
        expected_base: &'a Url,
        relative_path: &'a str,
        quota: RequestQuota<'a>,
    ) -> Self {
        Self {
            method,
            url,
            expected_base,
            relative_path,
            quota,
            is_mutation: false,
            body_bytes: None,
            extra_headers: None,
            response_limit: None,
            allow_not_modified: false,
        }
    }
}

enum ResolvedToken<'a> {
    Borrowed(&'a SecretString),
    Owned(SecretString),
}

struct GovernedResponse {
    url: Url,
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

/// Pure native HTTP/2 GitHub REST and GraphQL client.
///
/// Uses `reqwest` (`rustls-tls` + `http2` + `gzip`) with zero `gh` subprocesses,
/// origin-validated redirect handling preserving mutation method/body, conditional ETag caching,
/// and priority rate-limit governance.
pub struct GitHubClient {
    http: reqwest::Client,
    api_base_url: Url,
    graphql_url: Url,
    user_agent: String,
    api_version: String,
    max_redirects: usize,
    max_response_bytes: usize,
    clock: Arc<dyn Clock>,
    governor: Arc<RateLimitGovernor>,
    etag_cache: EtagCache,
    token_quota_scopes: Mutex<LruCache<AuthScope, AuthScope>>,
}

impl fmt::Debug for GitHubClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GitHubClient")
            .field("api_base_url", &self.api_base_url.as_str())
            .field("graphql_url", &self.graphql_url.as_str())
            .field("user_agent", &self.user_agent)
            .field("api_version", &self.api_version)
            .field("max_redirects", &self.max_redirects)
            .field("etag_cache", &self.etag_cache)
            .field("governor", &self.governor)
            .finish()
    }
}

impl GitHubClient {
    /// Returns a [`GitHubClientBuilder`] with production defaults.
    pub fn builder() -> GitHubClientBuilder {
        GitHubClientBuilder::default()
    }

    /// Constructs a [`GitHubClient`] with default system clock and Tokio sleeper.
    pub fn new(config: GitHubClientConfig) -> Result<Self> {
        Self::with_deps(config, Arc::new(SystemClock), Arc::new(TokioSleeper))
    }

    /// Constructs a [`GitHubClient`] with injected [`Clock`] and [`Sleeper`].
    pub fn with_deps(
        config: GitHubClientConfig,
        clock: Arc<dyn Clock>,
        sleeper: Arc<dyn Sleeper>,
    ) -> Result<Self> {
        if config.user_agent.trim().is_empty() {
            return Err(GitHubError::InvalidConfig(
                "user_agent must not be empty".to_owned(),
            ));
        }

        let mut default_headers = HeaderMap::new();
        default_headers.insert(
            USER_AGENT,
            HeaderValue::from_str(&config.user_agent).map_err(|err| {
                GitHubError::InvalidConfig(format!("invalid user_agent header: {err}"))
            })?,
        );
        default_headers.insert(ACCEPT, HeaderValue::from_static(ACCEPT_GITHUB_JSON));
        default_headers.insert(
            API_VERSION_HEADER,
            HeaderValue::from_str(&config.api_version).map_err(|err| {
                GitHubError::InvalidConfig(format!("invalid api_version header: {err}"))
            })?,
        );

        let http = reqwest::Client::builder()
            .use_rustls_tls()
            .gzip(true)
            .redirect(reqwest::redirect::Policy::none())
            .default_headers(default_headers)
            .timeout(config.request_timeout)
            .connect_timeout(config.connect_timeout)
            .build()
            .map_err(|err| {
                GitHubError::InvalidConfig(format!(
                    "failed to build reqwest client: {}",
                    err.without_url()
                ))
            })?;

        let graphql_url = config
            .graphql_url
            .unwrap_or_else(|| derive_graphql_url(&config.api_base_url));
        let governor = Arc::new(RateLimitGovernor::new(
            config.governor,
            Arc::clone(&clock),
            sleeper,
        ));
        let etag_cache = EtagCache::new(config.etag_cache_max_entries, config.etag_cache_max_bytes);

        Ok(Self {
            http,
            api_base_url: config.api_base_url,
            graphql_url,
            user_agent: config.user_agent,
            api_version: config.api_version,
            max_redirects: config.max_redirects,
            max_response_bytes: config.max_response_bytes.max(1),
            clock,
            governor,
            etag_cache,
            token_quota_scopes: Mutex::new(LruCache::new(DEFAULT_TOKEN_QUOTA_SCOPE_CAPACITY)),
        })
    }

    /// Associates an externally-minted installation bearer token with its GitHub App
    /// `installation_id` so default requests share primary quota and secondary backoff across
    /// repo-restricted tokens for the same installation while keeping [`EtagCache`] isolated by
    /// exact bearer token digest.
    pub fn register_token_installation(&self, token: &SecretString, installation_id: u64) {
        let token_scope = AuthScope::from_token(token);
        let quota_scope = AuthScope::from_installation_id(installation_id);
        let mut guard = self
            .token_quota_scopes
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.insert(token_scope, quota_scope);
    }

    fn resolve_quota_scope(&self, token: &SecretString, opts: &RequestOptions) -> AuthScope {
        if let Some(ref explicit) = opts.quota_scope {
            return explicit.clone();
        }
        if let Some(ref auth) = opts.auth_scope {
            return auth.clone();
        }
        let token_scope = AuthScope::from_token(token);
        let mut guard = self
            .token_quota_scopes
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.get(&token_scope).cloned().unwrap_or(token_scope)
    }

    /// Returns the configured REST API base URL.
    pub fn api_base_url(&self) -> &Url {
        &self.api_base_url
    }

    /// Returns the effective GraphQL endpoint URL.
    pub fn graphql_url(&self) -> &Url {
        &self.graphql_url
    }

    /// Returns the shared [`Clock`].
    pub fn clock(&self) -> &Arc<dyn Clock> {
        &self.clock
    }

    /// Returns the shared [`RateLimitGovernor`].
    pub fn governor(&self) -> &Arc<RateLimitGovernor> {
        &self.governor
    }

    /// Returns the bounded LRU [`EtagCache`].
    pub fn etag_cache(&self) -> &EtagCache {
        &self.etag_cache
    }

    /// Returns a point-in-time [`RateLimitSnapshot`] across all observed scopes.
    pub fn rate_limit_snapshot(&self) -> RateLimitSnapshot {
        self.governor.snapshot()
    }

    /// Returns a point-in-time [`RateLimitSnapshot`] scoped strictly to `auth_scope`.
    pub fn rate_limit_snapshot_for(&self, auth_scope: &AuthScope) -> RateLimitSnapshot {
        self.governor.snapshot_for(auth_scope)
    }

    /// Issues an unconditional REST `GET` request and deserializes the JSON body.
    pub async fn get<T: DeserializeOwned>(
        &self,
        token: &SecretString,
        path: &str,
        opts: RequestOptions,
    ) -> Result<T> {
        let response = self
            .send_path(
                token,
                RestRequest::new(Method::GET, path, None::<&()>),
                opts,
            )
            .await?;
        decode_response(&response.body)
    }

    /// Reads a Git blob using GitHub's raw media type. Oversized responses return `None`.
    pub async fn get_git_blob(
        &self,
        token: &SecretString,
        path: &str,
        max_bytes: usize,
        opts: RequestOptions,
    ) -> Result<Option<Vec<u8>>> {
        let headers = HeaderMap::from_iter([(
            ACCEPT,
            HeaderValue::from_static("application/vnd.github.raw+json"),
        )]);
        let mut request = RestRequest::new(Method::GET, path, None::<&()>);
        request.extra_headers = Some(&headers);
        request.response_limit = Some(max_bytes);
        match self.send_path(token, request, opts).await {
            Ok(response) => Ok(Some(response.body)),
            Err(GitHubError::Api {
                status: 200..=299, ..
            }) => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// Fetches a paginated JSON array starting at page 1 and follows same-origin `rel="next"` links.
    ///
    /// Full pages without a `Link` header continue by page number until the server supplies links.
    /// Returns `(items, truncated)`. A next link or full numbered page at `max_pages`, or a
    /// zero-page request, sets `truncated` to `true`.
    pub async fn get_paginated<T: DeserializeOwned>(
        &self,
        token: &SecretString,
        request: PaginatedGetRequest<'_>,
    ) -> Result<(Vec<T>, bool)> {
        self.get_paginated_envelope::<Vec<T>, T, _>(token, request, |items| items)
            .await
    }

    /// Like [`Self::get_paginated`], extracting each page's items from a JSON envelope.
    pub async fn get_paginated_envelope<P, T, F>(
        &self,
        token: &SecretString,
        request: PaginatedGetRequest<'_>,
        mut extract: F,
    ) -> Result<(Vec<T>, bool)>
    where
        P: DeserializeOwned,
        F: FnMut(P) -> Vec<T>,
    {
        let PaginatedGetRequest {
            base_path,
            per_page,
            max_pages,
            options,
        } = request;
        let mut base_url = self.resolve_url(base_path)?;
        let per_page = per_page.clamp(1, 100);
        let preserved_query: Vec<_> = base_url
            .query_pairs()
            .filter(|(k, v)| k != "page" && k != "per_page" && !(k.is_empty() && v.is_empty()))
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        base_url
            .query_pairs_mut()
            .clear()
            .extend_pairs(preserved_query)
            .append_pair("per_page", &per_page.to_string());

        let mut all = Vec::new();
        let mut next_url = None;
        for page in 1..=max_pages {
            let followed_link = next_url.is_some();
            let mut url = next_url.take().unwrap_or_else(|| {
                let mut url = base_url.clone();
                url.query_pairs_mut().append_pair("page", &page.to_string());
                url
            });
            url.set_fragment(None);
            let response = self
                .send_path(
                    token,
                    RestRequest::new(Method::GET, url.as_str(), None::<&()>),
                    options.clone(),
                )
                .await?;
            let batch = extract(decode_response(&response.body)?);
            let full_page = batch.len() >= per_page;
            all.extend(batch);
            if let Some(target) = next_link(&response.headers) {
                next_url = Some(resolve_response_url(
                    &response.url,
                    target,
                    &self.api_base_url,
                )?);
            } else if followed_link || response.headers.contains_key(LINK) || !full_page {
                return Ok((all, false));
            }
        }
        Ok((all, true))
    }

    /// Issues a conditional REST `GET` using `If-None-Match` when an `ETag` is cached.
    ///
    /// - On `304 Not Modified` (0 primary rate-limit cost), returns [`CacheOutcome::NotModified`]
    ///   deserialized from the cached payload.
    /// - On `200 OK`, validates/deserializes the response, updates the cache if an `ETag` header
    ///   was returned, and returns [`CacheOutcome::Fresh`].
    pub async fn get_conditional<T: DeserializeOwned>(
        &self,
        token: &SecretString,
        path: &str,
        opts: RequestOptions,
    ) -> Result<CacheOutcome<T>> {
        let url = self.resolve_url(path)?;
        let rel_path = self.relative_api_path(&url);
        let bucket = opts
            .bucket
            .unwrap_or_else(|| RateLimitBucket::infer_from_path(&rel_path));
        let priority = opts.effective_priority();
        let etag_scope = opts.effective_etag_scope(token);
        let quota_scope = self.resolve_quota_scope(token, &opts);
        let cache_target = match url.query() {
            Some(q) => format!("{rel_path}?{q}"),
            None => rel_path.clone(),
        };
        let cache_key = EtagCacheKey::new(etag_scope, &cache_target);
        let cached = self.etag_cache.get_shared(&cache_key);

        let mut extra_headers = HeaderMap::new();
        if let Some(ref entry) = cached
            && let Ok(val) = HeaderValue::from_str(&entry.etag)
        {
            extra_headers.insert(IF_NONE_MATCH, val);
        }

        let mut req = GovernedRequest::new(
            Method::GET,
            url,
            &self.api_base_url,
            &rel_path,
            RequestQuota {
                scope: &quota_scope,
                bucket,
                priority,
            },
        );
        req.extra_headers = Some(&extra_headers);
        req.allow_not_modified = true;
        let GovernedResponse {
            status,
            headers,
            body,
            ..
        } = self
            .execute_governed(req, || Ok(ResolvedToken::Borrowed(token)))
            .await?;

        if status == StatusCode::NOT_MODIFIED {
            if let Some(entry) = cached {
                return Ok(CacheOutcome::NotModified(decode_response(&entry.body)?));
            }
            return Err(GitHubError::Api {
                status: status.as_u16(),
                message: "received 304 Not Modified without a cached entry".to_owned(),
                body: None,
            });
        }

        let value: T = decode_response(&body)?;
        if let Some(etag) = headers
            .get(http::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.etag_cache.insert(cache_key, etag.to_owned(), body);
        }

        Ok(CacheOutcome::Fresh(value))
    }

    async fn mutate_json<B: Serialize + ?Sized, T: DeserializeOwned>(
        &self,
        token: &SecretString,
        request: RestRequest<'_, B>,
        opts: RequestOptions,
    ) -> Result<T> {
        let response = self.send_path(token, request, opts).await?;
        deserialize_json_or_empty(response.status, &response.body)
    }

    async fn mutate_empty<B: Serialize + ?Sized>(
        &self,
        token: &SecretString,
        request: RestRequest<'_, B>,
        opts: RequestOptions,
    ) -> Result<()> {
        let _ = self.send_path(token, request, opts).await?;
        Ok(())
    }

    /// Issues a REST `POST` with a JSON body and deserializes the JSON response.
    ///
    /// Handles bodyless `204 No Content` (or empty `2xx`) responses cleanly when `T` accepts
    /// JSON `null` (such as `()` or `Option<U>`), e.g. for `repository_dispatch`.
    pub async fn post<B: Serialize + ?Sized, T: DeserializeOwned>(
        &self,
        token: &SecretString,
        path: &str,
        body: &B,
        opts: RequestOptions,
    ) -> Result<T> {
        self.mutate_json(
            token,
            RestRequest::new(Method::POST, path, Some(body)),
            opts,
        )
        .await
    }

    /// Issues a REST `POST` with a JSON body and discards the response body (e.g. `204 No Content`
    /// endpoints such as `POST /repos/{owner}/{repo}/dispatches`).
    pub async fn post_no_content<B: Serialize + ?Sized>(
        &self,
        token: &SecretString,
        path: &str,
        body: &B,
        opts: RequestOptions,
    ) -> Result<()> {
        self.mutate_empty(
            token,
            RestRequest::new(Method::POST, path, Some(body)),
            opts,
        )
        .await
    }

    /// Issues a REST `POST` with no request body and deserializes the JSON response.
    ///
    /// Handles bodyless `204 No Content` (or empty `2xx`) responses cleanly when `T` accepts
    /// JSON `null` (such as `()` or `Option<U>`).
    pub async fn post_empty<T: DeserializeOwned>(
        &self,
        token: &SecretString,
        path: &str,
        opts: RequestOptions,
    ) -> Result<T> {
        self.mutate_json(
            token,
            RestRequest::new(Method::POST, path, None::<&()>),
            opts,
        )
        .await
    }

    /// Issues a REST `PATCH` with a JSON body and deserializes the JSON response.
    ///
    /// Handles bodyless `204 No Content` (or empty `2xx`) responses cleanly when `T` accepts
    /// JSON `null` (such as `()` or `Option<U>`).
    pub async fn patch<B: Serialize + ?Sized, T: DeserializeOwned>(
        &self,
        token: &SecretString,
        path: &str,
        body: &B,
        opts: RequestOptions,
    ) -> Result<T> {
        self.mutate_json(
            token,
            RestRequest::new(Method::PATCH, path, Some(body)),
            opts,
        )
        .await
    }

    /// Issues a REST `PUT` with a JSON body and deserializes the JSON response.
    ///
    /// Handles bodyless `204 No Content` (or empty `2xx`) responses cleanly when `T` accepts
    /// JSON `null` (such as `()` or `Option<U>`). For bodyless requests with no JSON body to
    /// send or deserialize, see [`Self::put_empty`] and [`Self::put_no_content`].
    pub async fn put<B: Serialize + ?Sized, T: DeserializeOwned>(
        &self,
        token: &SecretString,
        path: &str,
        body: &B,
        opts: RequestOptions,
    ) -> Result<T> {
        self.mutate_json(token, RestRequest::new(Method::PUT, path, Some(body)), opts)
            .await
    }

    /// Issues a REST `PUT` with no request body (accepts `204 No Content` or any `2xx`).
    pub async fn put_empty(
        &self,
        token: &SecretString,
        path: &str,
        opts: RequestOptions,
    ) -> Result<()> {
        self.mutate_empty(
            token,
            RestRequest::new(Method::PUT, path, None::<&()>),
            opts,
        )
        .await
    }

    /// Issues a REST `PUT` with a JSON body and discards the response body (e.g. `204 No Content`
    /// endpoints such as `PUT /repos/{owner}/{repo}/issues/{issue_number}/lock`).
    pub async fn put_no_content<B: Serialize + ?Sized>(
        &self,
        token: &SecretString,
        path: &str,
        body: &B,
        opts: RequestOptions,
    ) -> Result<()> {
        self.mutate_empty(token, RestRequest::new(Method::PUT, path, Some(body)), opts)
            .await
    }

    /// Issues a REST `DELETE` request (accepts `204 No Content` or any `2xx`).
    pub async fn delete(
        &self,
        token: &SecretString,
        path: &str,
        opts: RequestOptions,
    ) -> Result<()> {
        self.mutate_empty(
            token,
            RestRequest::new(Method::DELETE, path, None::<&()>),
            opts,
        )
        .await
    }

    /// Issues a REST `DELETE` request and deserializes the JSON response.
    pub async fn delete_json<T: DeserializeOwned>(
        &self,
        token: &SecretString,
        path: &str,
        opts: RequestOptions,
    ) -> Result<T> {
        self.mutate_json(
            token,
            RestRequest::new(Method::DELETE, path, None::<&()>),
            opts,
        )
        .await
    }

    /// Executes a GitHub GraphQL query against [`Self::graphql_url`] and validates `errors[]`.
    pub async fn graphql<V: Serialize, T: DeserializeOwned>(
        &self,
        token: &SecretString,
        query: &str,
        variables: &V,
        opts: RequestOptions,
    ) -> Result<T> {
        self.graphql_inner(token, GraphQlRequest { query, variables }, opts, false)
            .await
    }

    /// Like [`Self::graphql`], but returns what GitHub could read beside its errors, which the
    /// caller must check.
    pub async fn graphql_partial<V: Serialize, T: DeserializeOwned>(
        &self,
        token: &SecretString,
        query: &str,
        variables: &V,
        opts: RequestOptions,
    ) -> Result<(Option<T>, Vec<GraphQlErrorItem>)> {
        self.graphql_exchange(token, GraphQlRequest { query, variables }, opts, false)
            .await
    }

    /// Executes a GitHub GraphQL mutation against [`Self::graphql_url`], applying mutation pacing.
    pub async fn graphql_mutation<V: Serialize, T: DeserializeOwned>(
        &self,
        token: &SecretString,
        query: &str,
        variables: &V,
        opts: RequestOptions,
    ) -> Result<T> {
        self.graphql_inner(token, GraphQlRequest { query, variables }, opts, true)
            .await
    }

    /// Publishes a verified signed commit via GitHub's GraphQL `createCommitOnBranch` mutation
    /// in a single HTTP/2 round-trip.
    pub async fn create_commit_on_branch(
        &self,
        token: &SecretString,
        input: &CreateCommitInput,
    ) -> Result<String> {
        create_commit_on_branch(self, token, input).await
    }

    /// Publishes a verified signed commit via GitHub's GraphQL `createCommitOnBranch` mutation
    /// with explicit [`RequestOptions`].
    pub async fn create_commit_on_branch_with_options(
        &self,
        token: &SecretString,
        input: &CreateCommitInput,
        opts: RequestOptions,
    ) -> Result<String> {
        create_commit_on_branch_with_options(self, token, input, opts).await
    }

    pub(crate) async fn get_authenticated_app_with_signer(
        &self,
        app_id: u64,
        sign_jwt: impl FnOnce() -> Result<SecretString>,
    ) -> Result<AuthenticatedApp> {
        let path = "/app";
        let quota_scope = AuthScope::from_app_id(app_id);
        let req = GovernedRequest::new(
            Method::GET,
            self.resolve_url(path)?,
            &self.api_base_url,
            path,
            RequestQuota {
                scope: &quota_scope,
                bucket: RateLimitBucket::Core,
                priority: Priority::Normal,
            },
        );
        let response = self
            .execute_governed(req, || sign_jwt().map(ResolvedToken::Owned))
            .await?;
        decode_response(&response.body)
    }

    /// Mints a GitHub App installation access token using a signed RS256 App JWT.
    ///
    /// Derives a stable [`AuthScope::from_app_id`] from the JWT `iss` claim when present so
    /// `429 Retry-After` backoffs survive JWT timestamp rotation across retries.
    pub async fn mint_installation_token(
        &self,
        app_jwt: &SecretString,
        installation_id: u64,
        scope: &InstallationTokenScope,
    ) -> Result<InstallationToken> {
        let quota_scope = extract_app_id_from_jwt(app_jwt)
            .map(AuthScope::from_app_id)
            .unwrap_or_else(|| AuthScope::from_token(app_jwt));
        self.mint_installation_token_inner(quota_scope, installation_id, scope, || {
            Ok(app_jwt.clone())
        })
        .await
    }

    /// Mints a GitHub App installation access token with an explicit `app_id` so secondary
    /// rate-limit backoffs are keyed by [`AuthScope::from_app_id`] across JWT rotations.
    pub async fn mint_installation_token_for_app(
        &self,
        app_id: u64,
        app_jwt: &SecretString,
        installation_id: u64,
        scope: &InstallationTokenScope,
    ) -> Result<InstallationToken> {
        self.mint_installation_token_inner(
            AuthScope::from_app_id(app_id),
            installation_id,
            scope,
            || Ok(app_jwt.clone()),
        )
        .await
    }

    /// Mints a GitHub App installation access token by invoking `sign_jwt` **after** governor
    /// admission completes, ensuring long `Retry-After` sleeps never send an already-expired JWT.
    pub async fn mint_installation_token_with_signer<F>(
        &self,
        app_id: u64,
        installation_id: u64,
        scope: &InstallationTokenScope,
        sign_jwt: F,
    ) -> Result<InstallationToken>
    where
        F: FnOnce() -> Result<SecretString>,
    {
        self.mint_installation_token_inner(
            AuthScope::from_app_id(app_id),
            installation_id,
            scope,
            sign_jwt,
        )
        .await
    }

    async fn mint_installation_token_inner<F>(
        &self,
        quota_scope: AuthScope,
        installation_id: u64,
        scope: &InstallationTokenScope,
        sign_jwt: F,
    ) -> Result<InstallationToken>
    where
        F: FnOnce() -> Result<SecretString>,
    {
        #[derive(Serialize)]
        struct AccessTokenRequest<'a> {
            #[serde(skip_serializing_if = "Option::is_none")]
            repositories: Option<&'a [String]>,
            #[serde(skip_serializing_if = "Option::is_none")]
            permissions: Option<&'a BTreeMap<String, String>>,
        }

        #[derive(Deserialize)]
        struct AccessTokenResponse {
            token: SecretString,
            expires_at: String,
        }

        let path = format!("/app/installations/{installation_id}/access_tokens");
        let url = self.resolve_url(&path)?;
        let rel_path = self.relative_api_path(&url);
        let bucket = RateLimitBucket::AppTokens;
        let priority = Priority::Critical;

        let payload = AccessTokenRequest {
            repositories: scope.repositories.as_deref(),
            permissions: scope.permissions.as_ref(),
        };
        let has_body = payload.repositories.is_some() || payload.permissions.is_some();
        let body_bytes = if has_body {
            Some(serde_json::to_vec(&payload)?)
        } else {
            None
        };

        // Wait for governor admission FIRST (including any App-scoped `Retry-After` gate),
        // then sign the fresh RS256 App JWT with the post-wait clock!
        let mut req = GovernedRequest::new(
            Method::POST,
            url,
            &self.api_base_url,
            &rel_path,
            RequestQuota {
                scope: &quota_scope,
                bucket,
                priority,
            },
        );
        req.body_bytes = body_bytes.as_deref();
        let GovernedResponse {
            body: mut bytes, ..
        } = self
            .execute_governed(req, || sign_jwt().map(ResolvedToken::Owned))
            .await?;
        let parsed_res: std::result::Result<AccessTokenResponse, _> =
            serde_json::from_slice(&bytes);
        bytes.zeroize();
        let parsed = parsed_res.map_err(|_| {
            GitHubError::InvalidTokenResponse("failed to parse token payload".into())
        })?;
        if parsed.token.expose_secret().is_empty() {
            return Err(GitHubError::InvalidTokenResponse(
                "missing token field".to_owned(),
            ));
        }
        let expires_at = DateTime::parse_from_rfc3339(&parsed.expires_at)
            .map_err(|err| {
                GitHubError::InvalidTokenResponse(format!("invalid expires_at timestamp: {err}"))
            })?
            .with_timezone(&Utc);

        let minted = InstallationToken {
            token: parsed.token,
            expires_at,
            installation_id,
        };
        self.register_token_installation(&minted.token, installation_id);
        Ok(minted)
    }

    async fn graphql_inner<V: Serialize, T: DeserializeOwned>(
        &self,
        token: &SecretString,
        request: GraphQlRequest<'_, V>,
        opts: RequestOptions,
        is_mutation: bool,
    ) -> Result<T> {
        let (data, errors) = self
            .graphql_exchange(token, request, opts, is_mutation)
            .await?;
        if !errors.is_empty() {
            return Err(GitHubError::GraphQl { errors });
        }
        data.ok_or(GitHubError::GraphQlEmptyData)
    }

    async fn graphql_exchange<V: Serialize, T: DeserializeOwned>(
        &self,
        token: &SecretString,
        request: GraphQlRequest<'_, V>,
        opts: RequestOptions,
        is_mutation: bool,
    ) -> Result<(Option<T>, Vec<GraphQlErrorItem>)> {
        #[derive(Deserialize)]
        struct GraphQlResponse<T> {
            data: Option<T>,
            #[serde(default)]
            errors: Vec<GraphQlErrorItem>,
        }

        let bucket = opts.bucket.unwrap_or(RateLimitBucket::Graphql);
        let quota_scope = self.resolve_quota_scope(token, &opts);
        let body_bytes = serde_json::to_vec(&request)?;
        let mut req = GovernedRequest::new(
            Method::POST,
            self.graphql_url.clone(),
            &self.graphql_url,
            self.graphql_url.path(),
            RequestQuota {
                scope: &quota_scope,
                bucket,
                priority: opts.effective_priority(),
            },
        );
        req.is_mutation = is_mutation;
        req.body_bytes = Some(&body_bytes);
        let GovernedResponse { headers, body, .. } = self
            .execute_governed(req, || Ok(ResolvedToken::Borrowed(token)))
            .await?;

        let mut parsed: GraphQlResponse<T> = decode_response(&body)?;
        if !parsed.errors.is_empty() {
            let retry_after = RateLimitGovernor::parse_retry_after(&headers, self.clock.now());
            let has_secondary_msg = parsed
                .errors
                .iter()
                .any(|err| is_secondary_rate_limit_body(&err.message));
            let has_rate_limited_type = parsed.errors.iter().any(|err| {
                err.error_type
                    .as_deref()
                    .is_some_and(|t| t.eq_ignore_ascii_case("RATE_LIMITED"))
            });
            let remaining = parse_header::<u32>(&headers, "x-ratelimit-remaining");

            // Distinguish primary GraphQL exhaustion (`x-ratelimit-remaining: 0` with no
            // `Retry-After` or secondary/abuse message, already recorded on `Graphql` bucket)
            // from secondary/abuse limits that must open the shared `quota_scope` gate.
            if retry_after.is_some()
                || has_secondary_msg
                || (has_rate_limited_type && remaining != Some(0))
            {
                let (effective_wait, _) =
                    self.governor
                        .record_secondary_limit(&quota_scope, bucket, retry_after);
                warn!(
                    ?bucket,
                    retry_after_secs = effective_wait.as_secs(),
                    "github GraphQL 200 secondary rate-limit error triggered shared backoff"
                );
            }
            let secret = token.expose_secret();
            for item in &mut parsed.errors {
                redact_field(&mut item.message, secret);
                if let Some(kind) = &mut item.error_type {
                    redact_field(kind, secret);
                }
                for part in item.path.iter_mut().flatten() {
                    redact_json(part, secret);
                }
            }
        }
        Ok((parsed.data, parsed.errors))
    }

    async fn send_path<B: Serialize + ?Sized>(
        &self,
        token: &SecretString,
        request: RestRequest<'_, B>,
        opts: RequestOptions,
    ) -> Result<GovernedResponse> {
        let url = self.resolve_url(request.path)?;
        let rel_path = self.relative_api_path(&url);
        let bucket = opts
            .bucket
            .unwrap_or_else(|| RateLimitBucket::infer_from_path(&rel_path));
        let quota_scope = self.resolve_quota_scope(token, &opts);
        let body_bytes = request.body.map(serde_json::to_vec).transpose()?;
        let is_mutation = request.method != Method::GET;
        let mut req = GovernedRequest::new(
            request.method,
            url,
            &self.api_base_url,
            &rel_path,
            RequestQuota {
                scope: &quota_scope,
                bucket,
                priority: opts.effective_priority(),
            },
        );
        req.is_mutation = is_mutation;
        req.body_bytes = body_bytes.as_deref();
        req.extra_headers = request.extra_headers;
        req.response_limit = request.response_limit;
        self.execute_governed(req, || Ok(ResolvedToken::Borrowed(token)))
            .await
    }

    async fn execute_governed<'a, F>(
        &self,
        req: GovernedRequest<'_>,
        resolve_token: F,
    ) -> Result<GovernedResponse>
    where
        F: FnOnce() -> Result<ResolvedToken<'a>>,
    {
        let permit = self
            .governor
            .acquire(
                req.quota.scope,
                req.quota.bucket,
                req.quota.priority,
                req.is_mutation,
            )
            .await?;
        let token = resolve_token()?;
        let secret = match &token {
            ResolvedToken::Borrowed(t) => t,
            ResolvedToken::Owned(t) => t,
        };

        let (url, response) = self.execute_with_redirects(&req, secret).await?;
        let status = response.status();
        let headers = response.headers().clone();
        permit.complete_with_headers(&headers);

        debug!(
            method = %req.method,
            path = req.relative_path,
            status = status.as_u16(),
            bucket = ?req.quota.bucket,
            priority = ?req.quota.priority,
            is_mutation = req.is_mutation,
            "github request completed"
        );

        let body = if req.allow_not_modified && status == StatusCode::NOT_MODIFIED {
            Vec::new()
        } else if status.is_success() {
            let limit = req
                .response_limit
                .unwrap_or(self.max_response_bytes)
                .min(self.max_response_bytes);
            read_bounded_body(response, status, limit).await?
        } else {
            let body = read_bounded_error_text(response, self.max_response_bytes).await;
            return Err(self
                .rate_limit_error(&req, status, &headers, &body)
                .unwrap_or_else(|| decode_api_error(status, &body, secret)));
        };
        Ok(GovernedResponse {
            url,
            status,
            headers,
            body,
        })
    }

    /// Executes an HTTP request with explicit same-origin redirect handling.
    ///
    /// - Preserves the exact original HTTP method and body across `301`, `302`, `307`, and `308`
    ///   redirects per GitHub REST redirect semantics.
    /// - Rejects any redirect whose resolved origin differs from `expected_base.origin()` or that
    ///   injects userinfo, preventing bearer-token exfiltration.
    async fn execute_with_redirects(
        &self,
        req_spec: &GovernedRequest<'_>,
        token: &SecretString,
    ) -> Result<(Url, reqwest::Response)> {
        let mut method = req_spec.method.clone();
        let mut current_url = req_spec.url.clone();
        let mut send_body = req_spec.body_bytes;

        for hop in 0..=self.max_redirects {
            let mut req = self.http.request(method.clone(), current_url.clone());
            req = apply_bearer_auth(req, token)?;
            if let Some(headers) = req_spec.extra_headers {
                req = req.headers(headers.clone());
            }
            if let Some(bytes) = send_body {
                req = req
                    .header(CONTENT_TYPE, HeaderValue::from_static(CONTENT_TYPE_JSON))
                    .body(bytes.to_vec());
            }

            let response = req.send().await.map_err(reqwest::Error::without_url)?;
            let status = response.status();

            let is_preserve_redirect = matches!(
                status,
                StatusCode::MOVED_PERMANENTLY
                    | StatusCode::FOUND
                    | StatusCode::TEMPORARY_REDIRECT
                    | StatusCode::PERMANENT_REDIRECT
            );
            let is_see_other = status == StatusCode::SEE_OTHER;

            if !is_preserve_redirect && !is_see_other {
                return Ok((current_url, response));
            }

            self.governor.record_response_headers(
                req_spec.quota.scope,
                req_spec.quota.bucket,
                response.headers(),
            );

            if hop == self.max_redirects {
                return Err(GitHubError::Api {
                    status: status.as_u16(),
                    message: format!("exceeded maximum redirects ({})", self.max_redirects),
                    body: None,
                });
            }

            let raw_location = response
                .headers()
                .get(LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    GitHubError::InvalidUrl(format!(
                        "redirect HTTP {} missing valid Location header",
                        status.as_u16()
                    ))
                })?;

            let next_url =
                resolve_response_url(&current_url, raw_location, req_spec.expected_base)?;

            debug!(
                hop = hop + 1,
                status = status.as_u16(),
                method = %method,
                "following same-origin github redirect"
            );

            if is_see_other {
                method = Method::GET;
                send_body = None;
            }
            current_url = next_url;
        }

        unreachable!("redirect loop returns on hop == max_redirects or non-redirect status")
    }

    fn resolve_url(&self, path: &str) -> Result<Url> {
        let trimmed = path.trim();
        if trimmed.is_empty() {
            return Err(GitHubError::InvalidUrl("path must not be empty".to_owned()));
        }
        if has_backslash_before_query(trimmed) {
            return Err(GitHubError::InvalidUrl(
                "request path must not contain backslashes".to_owned(),
            ));
        }

        let resolved = if let Ok(parsed) = Url::parse(trimmed) {
            parsed
        } else {
            if trimmed.starts_with("//") {
                return Err(GitHubError::InvalidUrl(
                    "protocol-relative URLs are not allowed".to_owned(),
                ));
            }
            let mut base = self.api_base_url.clone();
            if !base.path().ends_with('/') {
                let with_slash = format!("{}/", base.path());
                base.set_path(&with_slash);
            }
            let relative = trimmed.trim_start_matches('/');
            base.join(relative)
                .map_err(|err| GitHubError::InvalidUrl(format!("failed to join path: {err}")))?
        };

        validate_target_url(&resolved, &self.api_base_url)?;
        Ok(resolved)
    }

    /// Extracts the normalized API path relative to `self.api_base_url` (stripping e.g. `/api/v3`
    /// on GitHub Enterprise or `/` on dotcom) for consistent bucket inference and ETag keying.
    fn relative_api_path(&self, resolved: &Url) -> String {
        let base_prefix = self.api_base_url.path().trim_end_matches('/');
        let full_path = resolved.path();
        let stripped = if base_prefix.is_empty() {
            full_path
        } else if let Some(rest) = full_path.strip_prefix(base_prefix) {
            if rest.is_empty() || rest.starts_with('/') {
                rest
            } else {
                full_path
            }
        } else {
            full_path
        };
        stripped.trim_start_matches('/').to_owned()
    }

    fn rate_limit_error(
        &self,
        req: &GovernedRequest<'_>,
        status: StatusCode,
        headers: &HeaderMap,
        body: &str,
    ) -> Option<GitHubError> {
        let (auth_scope, bucket, priority) =
            (req.quota.scope, req.quota.bucket, req.quota.priority);
        let now = self.clock.now();
        let retry_after = RateLimitGovernor::parse_retry_after(headers, now);

        if status == StatusCode::TOO_MANY_REQUESTS
            || (status == StatusCode::FORBIDDEN
                && (retry_after.is_some() || is_secondary_rate_limit_body(body)))
        {
            let (effective_wait, retry_at) =
                self.governor
                    .record_secondary_limit(auth_scope, bucket, retry_after);
            warn!(
                ?bucket,
                status = status.as_u16(),
                retry_after_secs = effective_wait.as_secs(),
                "github secondary rate limit"
            );
            return Some(GitHubError::SecondaryRateLimited {
                bucket,
                retry_after: effective_wait,
                retry_at,
            });
        }

        if status == StatusCode::FORBIDDEN {
            let remaining = parse_header::<u32>(headers, "x-ratelimit-remaining");
            if remaining == Some(0) {
                let reset_at = parse_header::<i64>(headers, "x-ratelimit-reset")
                    .and_then(|secs| DateTime::from_timestamp(secs, 0))
                    .unwrap_or(now);
                return Some(GitHubError::RateLimited {
                    bucket,
                    priority,
                    retry_at: reset_at,
                    reason: RateLimitReason::PrimaryExhausted,
                });
            }
        }

        None
    }
}

fn decode_api_error(status: StatusCode, body: &str, token: &SecretString) -> GitHubError {
    let mut decoded = serde_json::from_str::<serde_json::Value>(body).ok();
    if let Some(value) = &mut decoded {
        redact_json(value, token.expose_secret());
    }
    let message = decoded
        .as_ref()
        .and_then(|v| v.get("message")?.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| status.canonical_reason().unwrap_or("request failed"))
        .to_owned();
    if status == StatusCode::UNAUTHORIZED {
        return GitHubError::Unauthorized { message };
    }

    if status == StatusCode::NOT_FOUND {
        return GitHubError::NotFound { message };
    }

    GitHubError::Api {
        status: status.as_u16(),
        message,
        body: decoded.map(|v| v.to_string()),
    }
}

async fn read_bounded_body(
    mut response: reqwest::Response,
    status: StatusCode,
    max_bytes: usize,
) -> Result<Vec<u8>> {
    let limit = max_bytes.max(1);
    if let Some(len) = response.content_length()
        && len > limit as u64
    {
        return Err(GitHubError::Api {
            status: status.as_u16(),
            message: format!("response body exceeded maximum allowed size ({limit} bytes)"),
            body: None,
        });
    }
    let mut out = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)?
    {
        if out.len().saturating_add(chunk.len()) > limit {
            return Err(GitHubError::Api {
                status: status.as_u16(),
                message: format!("response body exceeded maximum allowed size ({limit} bytes)"),
                body: None,
            });
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

async fn read_bounded_error_text(mut response: reqwest::Response, max_bytes: usize) -> String {
    let limit = max_bytes.clamp(1, 1024 * 1024);
    let mut out = Vec::new();
    while let Ok(Some(chunk)) = response.chunk().await {
        let remaining = limit.saturating_sub(out.len());
        if remaining == 0 {
            break;
        }
        out.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
        if out.len() >= limit {
            break;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn has_backslash_before_query(input: &str) -> bool {
    let before_query = input.split(['?', '#']).next().unwrap_or(input);
    before_query.contains('\\')
}

fn resolve_response_url(current: &Url, target: &str, expected_base: &Url) -> Result<Url> {
    if has_backslash_before_query(target) {
        return Err(GitHubError::InvalidUrl(
            "response URL must not contain backslashes".to_owned(),
        ));
    }
    let url = current
        .join(target)
        .map_err(|err| GitHubError::InvalidUrl(format!("invalid response URL: {err}")))?;
    validate_target_url(&url, expected_base)?;
    Ok(url)
}

fn validate_target_url(resolved: &Url, expected_base: &Url) -> Result<()> {
    if resolved.scheme() != expected_base.scheme() || resolved.origin() != expected_base.origin() {
        return Err(GitHubError::InvalidUrl(
            "resolved URL origin does not match configured GitHub API origin".to_owned(),
        ));
    }
    if resolved.username() != expected_base.username()
        || resolved.password() != expected_base.password()
    {
        return Err(GitHubError::InvalidUrl(
            "resolved URL must not contain embedded userinfo credentials".to_owned(),
        ));
    }
    Ok(())
}

fn apply_bearer_auth(
    req: reqwest::RequestBuilder,
    token: &SecretString,
) -> Result<reqwest::RequestBuilder> {
    let bearer = Zeroizing::new(format!("Bearer {}", token.expose_secret()));
    let mut header_val = HeaderValue::from_str(&bearer).map_err(|_| {
        GitHubError::InvalidConfig("bearer token contains invalid header characters".to_owned())
    })?;
    header_val.set_sensitive(true);
    Ok(req.header(AUTHORIZATION, header_val))
}

fn redact_field(field: &mut String, secret: &str) {
    if !secret.is_empty() && field.contains(secret) {
        *field = "[REDACTED]".into();
    }
}

fn redact_json(value: &mut serde_json::Value, secret: &str) {
    use serde_json::Value;
    match value {
        Value::String(s) => redact_field(s, secret),
        Value::Array(items) => {
            for item in items {
                redact_json(item, secret);
            }
        }
        Value::Object(fields) => {
            fields.retain(|key, item| {
                redact_json(item, secret);
                secret.is_empty() || !key.contains(secret)
            });
        }
        _ => {}
    }
}

// Serde type errors can quote arbitrary decoded values from a remote response.
fn decode_response<T: DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    serde_json::from_slice(bytes).map_err(|err| {
        GitHubError::Json(serde::de::Error::custom(format!(
            "invalid GitHub response at line {} column {}",
            err.line(),
            err.column()
        )))
    })
}

fn deserialize_json_or_empty<T: DeserializeOwned>(status: StatusCode, bytes: &[u8]) -> Result<T> {
    if status == StatusCode::NO_CONTENT || bytes.iter().all(u8::is_ascii_whitespace) {
        return decode_response(b"null");
    }
    decode_response(bytes)
}

fn extract_app_id_from_jwt(app_jwt: &SecretString) -> Option<u64> {
    #[derive(Deserialize)]
    struct JwtIss {
        iss: serde_json::Value,
    }
    let payload_b64 = app_jwt.expose_secret().split('.').nth(1)?;
    let decoded = BASE64_URL_SAFE_NO_PAD.decode(payload_b64).ok()?;
    let claims: JwtIss = serde_json::from_slice(&decoded).ok()?;
    claims
        .iss
        .as_u64()
        .or_else(|| claims.iss.as_str().and_then(|s| s.parse::<u64>().ok()))
}

fn is_secondary_rate_limit_body(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    lower.contains("secondary rate limit") || lower.contains("abuse detection")
}

#[cfg(test)]
mod tests {
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    #[tokio::test]
    async fn redirect_transport_failure_omits_reflected_path_and_query() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            for target in ["/start", "/ghs_redirect?secret=ghs_redirect"] {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                assert_eq!(line.split_whitespace().nth(1), Some(target));
                loop {
                    line.clear();
                    assert_ne!(stream.read_line(&mut line).await.unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                }
                if target == "/start" {
                    stream.write_all(b"HTTP/1.1 302 Found\r\nLocation: /ghs_redirect?secret=ghs_redirect\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
                }
                // Drop the second connection before sending any response.
            }
        });
        let client = GitHubClient::builder().api_base_url(base).build().unwrap();
        let err = client
            .get::<u64>(
                &SecretString::from("ghs_redirect"),
                "/start",
                RequestOptions::default(),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, GitHubError::Transport(_)));
        server.await.unwrap();
        assert!(!format!("{err} {err:?}").contains("ghs_redirect"));
    }

    #[tokio::test]
    async fn pagination_follows_the_next_link_even_after_a_short_page() {
        let server = MockServer::start().await;
        let client = GitHubClient::builder()
            .api_base_url(format!("{}/api/v3", server.uri()))
            .build()
            .unwrap();
        let token = SecretString::from("ghs_test");

        Mock::given(method("GET"))
            .and(path("/api/v3/items"))
            .and(query_param("page", "1"))
            .and(query_param("per_page", "2"))
            .and(query_param("state", "open"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header(
                        "link",
                        format!(
                            "<{}/api/v3/cursor-items?after=a,b>; rel=\"next\", </ignored>; rel=\"last\"",
                            server.uri()
                        ),
                    )
                    .set_body_json([1]),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v3/cursor-items"))
            .and(query_param("after", "a,b"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("location", "/api/v3/canonical-items?after=a,b"),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v3/canonical-items"))
            .and(query_param("after", "a,b"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("link", "<?after=c>; rel=next")
                    .set_body_json([2]),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v3/canonical-items"))
            .and(query_param("after", "c"))
            .respond_with(ResponseTemplate::new(200).set_body_json([3, 4]))
            .mount(&server)
            .await;

        for (limit, expected, truncated) in [
            (1, vec![1], true),
            (2, vec![1, 2], true),
            (3, vec![1, 2, 3, 4], false),
            (4, vec![1, 2, 3, 4], false),
        ] {
            let result = client
                .get_paginated(
                    &token,
                    PaginatedGetRequest {
                        base_path: "/items?page=7&state=open&per_page=1#top",
                        per_page: 2,
                        max_pages: limit,
                        options: RequestOptions::default(),
                    },
                )
                .await
                .unwrap();
            assert_eq!(result, (expected, truncated), "limit={limit}");
        }
    }

    #[tokio::test]
    async fn pagination_rejects_cross_origin_links_before_sending_a_request() {
        let api = MockServer::start().await;
        let foreign = MockServer::start().await;
        let client = GitHubClient::builder()
            .api_base_url(api.uri())
            .build()
            .unwrap();
        let token = SecretString::from("ghs_test");
        Mock::given(method("GET"))
            .and(path("/items"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("link", format!("<{}/items>; rel=next", foreign.uri()))
                    .set_body_json([1]),
            )
            .expect(1)
            .mount(&api)
            .await;

        for (start, max_pages) in [(foreign.uri(), 0), ("/items".to_owned(), 2)] {
            let err = client
                .get_paginated::<u64>(
                    &token,
                    PaginatedGetRequest {
                        base_path: &start,
                        per_page: 2,
                        max_pages,
                        options: RequestOptions::default(),
                    },
                )
                .await
                .unwrap_err();
            assert!(matches!(err, GitHubError::InvalidUrl(_)));
        }
        assert!(foreign.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn pagination_preserves_envelope_query_parameters_on_numbered_pages() {
        let srv = MockServer::start().await;
        let tok = SecretString::from("ghs_test");
        let client = GitHubClient::builder()
            .api_base_url(srv.uri())
            .build()
            .unwrap();

        #[derive(Deserialize)]
        struct Envelope {
            check_runs: Vec<String>,
        }
        Mock::given(method("GET"))
            .and(path("/repos/o/r/commits/abc/check-runs"))
            .and(query_param("filter", "all"))
            .and(query_param("per_page", "2"))
            .and(query_param("page", "1"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"check_runs": ["ci", "lint"]})),
            )
            .mount(&srv)
            .await;
        Mock::given(method("GET"))
            .and(path("/repos/o/r/commits/abc/check-runs"))
            .and(query_param("filter", "all"))
            .and(query_param("per_page", "2"))
            .and(query_param("page", "2"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("link", "</ignored>; rel=prev")
                    .set_body_json(serde_json::json!({"check_runs": ["deploy", "smoke"]})),
            )
            .mount(&srv)
            .await;

        for env_path in [
            "/repos/o/r/commits/abc/check-runs?filter=all",
            "/repos/o/r/commits/abc/check-runs?filter=all&",
            "/repos/o/r/commits/abc/check-runs?page=7&filter=all&per_page=50&#top",
        ] {
            let (runs, truncated) = client
                .get_paginated_envelope::<Envelope, _, _>(
                    &tok,
                    PaginatedGetRequest {
                        base_path: env_path,
                        per_page: 2,
                        max_pages: 5,
                        options: RequestOptions::default(),
                    },
                    |e| e.check_runs,
                )
                .await
                .unwrap();
            assert_eq!(
                runs,
                vec!["ci", "lint", "deploy", "smoke"],
                "env_path={env_path}"
            );
            assert!(!truncated, "env_path={env_path}");
        }

        for req in srv.received_requests().await.unwrap() {
            assert!(req.url.fragment().is_none(), "url={}", req.url);
            let pairs: Vec<_> = req.url.query_pairs().collect();
            assert_eq!(pairs.iter().filter(|(k, _)| k == "page").count(), 1);
            assert_eq!(pairs.iter().filter(|(k, _)| k == "per_page").count(), 1);
            assert!(!pairs.iter().any(|(k, v)| k.is_empty() && v.is_empty()));
        }
    }
}
