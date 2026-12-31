//! Upstream HTTP/2 GitHub proxy with token injection and strict response scrubbing.
//!
//! Installation tokens are attached ONLY to the outbound `reqwest` request and are stripped
//! from all response headers and bodies before any bytes are returned to a lane. Redirects
//! are disabled (`redirect::Policy::none()`) so upstream redirects cannot leak `Authorization`.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use foreman_github::{AuthScope, Priority, RateLimitBucket, RateLimitGovernor};
use foreman_protocol::redact::{REDACTED, SecretScrubber};
use memchr::memmem;
use secrecy::{ExposeSecret, SecretString};
use serde_json::Value;
use thiserror::Error;
use url::Url;
use zeroize::Zeroizing;

/// Default GitHub GraphQL upstream base URL.
pub const DEFAULT_GITHUB_API_BASE_URL: &str = "https://api.github.com";

const RELAY_USER_AGENT: &str = "foreman-relayd/2.0";

/// Headers always stripped from upstream responses before returning to lanes.
const STRIPPED_RESPONSE_HEADERS: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "proxy-authenticate",
    "set-cookie",
    "cookie",
    "www-authenticate",
    "x-oauth-scopes",
    "x-accepted-oauth-scopes",
];

/// Errors produced during upstream HTTP forwarding.
#[derive(Debug, Error)]
pub enum ProxyError {
    #[error("failed to construct upstream HTTP client: {0}")]
    ClientBuild(String),

    #[error("failed to construct upstream URL: {0}")]
    InvalidUrl(String),

    #[error("upstream request failed: {0}")]
    Upstream(String),

    #[error("upstream response exceeded maximum allowed size ({limit} bytes)")]
    ResponseTooLarge { limit: usize },

    #[error("upstream GitHub rate limit active: {0}")]
    RateLimited(String),
}

/// Scrubbed upstream HTTP response returned to a lane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScrubbedResponse {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

pub struct GraphqlCall<'a> {
    pub query: &'a str,
    pub variables: Option<&'a Value>,
    pub operation_name: Option<&'a str>,
    pub is_mutation: bool,
}

/// Persistent pooled HTTP/2 client forwarding allowlisted requests to upstream GitHub
/// through a shared [`RateLimitGovernor`].
#[derive(Clone)]
pub struct UpstreamProxy {
    client: reqwest::Client,
    api_base_url: Url,
    governor: Arc<RateLimitGovernor>,
}

impl UpstreamProxy {
    pub fn with_governor(
        api_base_url: Url,
        governor: Arc<RateLimitGovernor>,
    ) -> Result<Self, ProxyError> {
        let client = reqwest::Client::builder()
            .user_agent(RELAY_USER_AGENT)
            .redirect(reqwest::redirect::Policy::none())
            .pool_max_idle_per_host(16)
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|err| ProxyError::ClientBuild(err.to_string()))?;

        Ok(Self {
            client,
            api_base_url,
            governor,
        })
    }

    pub fn governor(&self) -> &Arc<RateLimitGovernor> {
        &self.governor
    }

    /// Forwards an allowlisted GitHub GraphQL request to `{api_base_url}/graphql`,
    /// pacing through [`RateLimitGovernor`] and bounding upstream response reads.
    pub async fn forward_graphql(
        &self,
        call: GraphqlCall<'_>,
        auth: (&SecretString, Option<u64>),
        max_response_bytes: usize,
    ) -> Result<ScrubbedResponse, ProxyError> {
        let GraphqlCall {
            query,
            variables,
            operation_name,
            is_mutation,
        } = call;
        let url = join_base_url(&self.api_base_url, "/graphql")?;
        let mut payload = serde_json::Map::new();
        payload.insert("query".to_owned(), Value::String(query.to_owned()));
        if let Some(vars) = variables {
            payload.insert("variables".to_owned(), vars.clone());
        }
        if let Some(op_name) = operation_name {
            payload.insert(
                "operationName".to_owned(),
                Value::String(op_name.to_owned()),
            );
        }

        let builder = self.client.post(url).json(&Value::Object(payload));
        let traffic = (RateLimitBucket::Graphql, is_mutation);
        self.send(builder, auth, traffic, max_response_bytes).await
    }

    /// Reads a relay-authored REST path below `api_base_url`.
    pub(crate) async fn get(
        &self,
        path_and_query: &str,
        auth: (&SecretString, Option<u64>),
        max_response_bytes: usize,
    ) -> Result<ScrubbedResponse, ProxyError> {
        let url = join_base_url(&self.api_base_url, path_and_query)?;
        let traffic = (RateLimitBucket::Core, false);
        self.send(self.client.get(url), auth, traffic, max_response_bytes)
            .await
    }

    async fn send(
        &self,
        builder: reqwest::RequestBuilder,
        (token, installation_id): (&SecretString, Option<u64>),
        (bucket, is_mutation): (RateLimitBucket, bool),
        max_response_bytes: usize,
    ) -> Result<ScrubbedResponse, ProxyError> {
        let quota_scope = installation_id
            .map(AuthScope::from_installation_id)
            .unwrap_or_else(|| AuthScope::from_token(token));
        let permit = self
            .governor
            .acquire(&quota_scope, bucket, Priority::Normal, is_mutation)
            .await
            .map_err(|err| ProxyError::RateLimited(err.to_string()))?;
        let auth_header = Zeroizing::new(format!("Bearer {}", token.expose_secret()));
        let builder = builder
            .header("accept", "application/vnd.github+json")
            .header("authorization", auth_header.as_str());
        drop(auth_header);

        execute_and_scrub(
            builder,
            token,
            max_response_bytes,
            (&self.governor, &quota_scope, bucket, permit),
        )
        .await
    }
}

fn join_base_url(base: &Url, path_and_query: &str) -> Result<Url, ProxyError> {
    let base_trimmed = base.as_str().trim_end_matches('/');
    let full = format!("{base_trimmed}{path_and_query}");
    Url::parse(&full).map_err(|err| ProxyError::InvalidUrl(err.to_string()))
}

fn scrub_response_headers(
    headers: &reqwest::header::HeaderMap,
    redactor: &TokenRedactor,
) -> BTreeMap<String, String> {
    let mut safe_headers = BTreeMap::new();
    for (name, value) in headers {
        let lower = name.as_str().to_ascii_lowercase();
        if STRIPPED_RESPONSE_HEADERS.contains(&lower.as_str()) {
            continue;
        }
        if let Ok(val_str) = value.to_str() {
            safe_headers.insert(lower, redactor.scrub_text(val_str));
        }
    }
    safe_headers
}

struct TokenRedactor(SecretScrubber);

impl TokenRedactor {
    fn new(token: &SecretString) -> Self {
        Self(SecretScrubber::new([token.expose_secret()]))
    }

    fn scrub_bytes(&self, input: &[u8]) -> Vec<u8> {
        scrub_ghs_tokens(&self.0.redact_known_bytes(input))
    }

    fn scrub_text(&self, input: &str) -> String {
        let bytes = self.scrub_bytes(input.as_bytes());
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

fn is_secondary_rate_limit_text(body: &[u8]) -> bool {
    let lower = String::from_utf8_lossy(body).to_ascii_lowercase();
    lower.contains("secondary rate limit")
        || lower.contains("abuse detection")
        || lower.contains("too many requests")
}

async fn execute_and_scrub(
    builder: reqwest::RequestBuilder,
    token: &SecretString,
    max_response_bytes: usize,
    (governor, quota_scope, bucket, permit): (
        &RateLimitGovernor,
        &AuthScope,
        RateLimitBucket,
        foreman_github::PermitGuard,
    ),
) -> Result<ScrubbedResponse, ProxyError> {
    let limit = max_response_bytes.max(1);
    let redactor = TokenRedactor::new(token);
    let mut resp = builder
        .send()
        .await
        .map_err(|err| ProxyError::Upstream(redactor.scrub_text(&err.to_string())))?;

    let status = resp.status().as_u16();
    let raw_headers = resp.headers().clone();
    permit.complete_with_headers(&raw_headers);

    if let Some(content_len) = resp.content_length()
        && content_len > limit as u64
    {
        return Err(ProxyError::ResponseTooLarge { limit });
    }

    let safe_headers = scrub_response_headers(&raw_headers, &redactor);

    let mut raw_body = Zeroizing::new(Vec::new());
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|err| ProxyError::Upstream(redactor.scrub_text(&err.to_string())))?
    {
        if raw_body.len().saturating_add(chunk.len()) > limit {
            return Err(ProxyError::ResponseTooLarge { limit });
        }
        raw_body.extend_from_slice(&chunk);
    }

    let body = redactor.scrub_bytes(&raw_body);
    drop(raw_body);

    let retry_after = RateLimitGovernor::parse_retry_after(&raw_headers, governor.now());
    if status == 429
        || (status == 403 && (retry_after.is_some() || is_secondary_rate_limit_text(&body)))
    {
        governor.record_secondary_limit(quota_scope, bucket, retry_after);
    }

    Ok(ScrubbedResponse {
        status,
        headers: safe_headers,
        body,
    })
}

/// Scrubs the exact installation token, its Git Basic-auth base64 form, URL-encoded forms
/// (uppercase and lowercase hex), and any GitHub installation token pattern (`ghs_...`) from a
/// UTF-8 string.
pub fn scrub_text(input: &str, token: &SecretString) -> String {
    TokenRedactor::new(token).scrub_text(input)
}

/// Scrubs secret tokens from arbitrary response bytes (preserving binary payloads when no
/// secret sequence appears).
pub fn scrub_bytes(input: &[u8], token: &SecretString) -> Vec<u8> {
    TokenRedactor::new(token).scrub_bytes(input)
}

/// Defense-in-depth scrub for GitHub server-to-server installation tokens (`ghs_[A-Za-z0-9_]{20,}`).
fn scrub_ghs_tokens(input: &[u8]) -> Vec<u8> {
    const PREFIX: &[u8] = b"ghs_";
    const MIN_SUFFIX: usize = 20;

    let mut out = Vec::with_capacity(input.len());
    let mut copied = 0;
    for at in memmem::find_iter(input, PREFIX) {
        let suffix = &input[at + PREFIX.len()..];
        let len = suffix
            .iter()
            .take_while(|b| b.is_ascii_alphanumeric() || **b == b'_')
            .count();
        if at < copied || len < MIN_SUFFIX {
            continue;
        }
        out.extend_from_slice(&input[copied..at]);
        out.extend_from_slice(REDACTED.as_bytes());
        copied = at + PREFIX.len() + len;
    }
    out.extend_from_slice(&input[copied..]);
    out
}
