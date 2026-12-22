//! Bounded LRU `ETag` / `If-None-Match` cache scoped by authentication identity.

use std::fmt;
use std::sync::{Arc, Mutex};

use hashlink::LinkedHashMap;
use secrecy::{ExposeSecret, SecretString};
use sha2::{Digest, Sha256};

/// Default maximum number of cached ETag entries.
pub const DEFAULT_ETAG_MAX_ENTRIES: usize = 256;

/// Default maximum total cached response body bytes (32 MiB).
pub const DEFAULT_ETAG_MAX_BYTES: usize = 32 * 1024 * 1024;

/// Result of a conditional `GET` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CacheOutcome<T> {
    /// Server returned `200 OK` with fresh payload (cache updated if `ETag` was present).
    Fresh(T),
    /// Server returned `304 Not Modified` (0 primary rate-limit cost) and payload was served from cache.
    NotModified(T),
}

impl<T> CacheOutcome<T> {
    /// Consumes the outcome and returns the inner payload.
    pub fn into_inner(self) -> T {
        match self {
            CacheOutcome::Fresh(v) | CacheOutcome::NotModified(v) => v,
        }
    }

    /// Borrows the inner payload.
    pub fn value(&self) -> &T {
        match self {
            CacheOutcome::Fresh(v) | CacheOutcome::NotModified(v) => v,
        }
    }

    /// Returns `true` if served from cache via `304 Not Modified`.
    pub fn is_not_modified(&self) -> bool {
        matches!(self, CacheOutcome::NotModified(_))
    }

    /// Returns `true` if freshly fetched from the server.
    pub fn is_fresh(&self) -> bool {
        matches!(self, CacheOutcome::Fresh(_))
    }
}

impl<T> AsRef<T> for CacheOutcome<T> {
    fn as_ref(&self) -> &T {
        self.value()
    }
}

/// Opaque authentication scope tag preventing cache cross-contamination between tokens/installations.
///
/// Raw bearer tokens are never stored; [`AuthScope::from_token`] hashes the token with SHA-256.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AuthScope(String);

impl AuthScope {
    fn hashed(domain: &[u8], prefix: &str, payload: &[u8]) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(domain);
        hasher.update(payload);
        Self(format!("{prefix}{:x}", hasher.finalize()))
    }

    /// Derives an opaque scope identifier from a bearer token using domain-separated SHA-256.
    pub fn from_token(token: &SecretString) -> Self {
        Self::hashed(b"token:", "tok:", token.expose_secret().as_bytes())
    }

    /// Derives a stable opaque scope identifier for a GitHub App ID using domain-separated SHA-256.
    ///
    /// Unlike [`Self::from_token`] over a short-lived App JWT (whose `iat`/`exp` rotate every
    /// second), this scope remains stable across JWT re-signing so `429 Retry-After` backoffs
    /// persist across token-mint retries for the same App.
    pub fn from_app_id(app_id: u64) -> Self {
        Self::hashed(b"app:", "app:", &app_id.to_be_bytes())
    }

    /// Derives a stable opaque scope identifier for a GitHub App installation ID using
    /// domain-separated SHA-256.
    ///
    /// Intended for [`crate::RequestOptions::quota_scope`] so distinct repo-restricted tokens
    /// minted for the same installation share primary quota and secondary backoff while remaining
    /// strictly isolated in [`EtagCache`] by their bearer token digest.
    pub fn from_installation_id(installation_id: u64) -> Self {
        Self::hashed(b"installation:", "inst:", &installation_id.to_be_bytes())
    }

    /// Creates an explicit named auth scope (for example, `"installation:12345:reviewer"`).
    pub fn named(label: impl Into<String>) -> Self {
        Self(format!("named:{}", label.into()))
    }

    /// Scope for unauthenticated requests.
    pub fn anonymous() -> Self {
        Self("anon".to_owned())
    }

    /// Returns the opaque scope key string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for AuthScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Safe to display: contains only a SHA-256 hex digest or explicit non-secret label.
        f.debug_tuple("AuthScope").field(&self.0).finish()
    }
}

/// Canonical cache key composed of `(auth_scope, normalized_endpoint, sorted_query)`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EtagCacheKey {
    auth_scope: AuthScope,
    normalized_target: String,
}

impl EtagCacheKey {
    /// Constructs a canonical cache key from an [`AuthScope`] and a request path + optional query string.
    pub fn new(auth_scope: AuthScope, path_and_query: &str) -> Self {
        Self {
            auth_scope,
            normalized_target: normalize_path_and_query(path_and_query),
        }
    }

    /// Returns the normalized endpoint and query string.
    pub fn normalized_target(&self) -> &str {
        &self.normalized_target
    }

    /// Returns the auth scope component.
    pub fn auth_scope(&self) -> &AuthScope {
        &self.auth_scope
    }
}

/// Normalizes a path + optional query string so equivalent URLs map to the same cache key.
///
/// - Trims leading slashes and collapses duplicate slashes in the path.
/// - Sorts query parameters deterministically by `(key, value)`.
pub fn normalize_path_and_query(path_and_query: &str) -> String {
    let trimmed = path_and_query.trim();
    let (raw_path, raw_query) = match trimmed.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (trimmed, None),
    };

    let mut normalized_path = String::new();
    for segment in raw_path.split('/').filter(|seg| !seg.is_empty()) {
        if !normalized_path.is_empty() {
            normalized_path.push('/');
        }
        normalized_path.push_str(segment);
    }

    let Some(query) = raw_query else {
        return normalized_path;
    };

    let query_no_frag = query.split('#').next().unwrap_or("");
    let mut pairs: Vec<(String, String)> = url::form_urlencoded::parse(query_no_frag.as_bytes())
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if pairs.is_empty() {
        return normalized_path;
    }

    pairs.sort();
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in pairs {
        serializer.append_pair(&k, &v);
    }
    let normalized_query = serializer.finish();

    format!("{normalized_path}?{normalized_query}")
}

/// Cached `ETag` and raw response payload bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedResponse {
    pub etag: String,
    pub body: Vec<u8>,
}

#[derive(Clone)]
pub(crate) struct SharedCachedResponse {
    pub(crate) etag: String,
    pub(crate) body: Arc<[u8]>,
}

impl SharedCachedResponse {
    fn byte_len(&self) -> usize {
        self.etag.len().saturating_add(self.body.len())
    }
}

struct CacheInner {
    entries: LinkedHashMap<EtagCacheKey, SharedCachedResponse>,
    total_bytes: usize,
}

/// Thread-safe, capacity- and byte-bounded LRU cache for GitHub `ETag` conditional GETs.
pub struct EtagCache {
    max_entries: usize,
    max_bytes: usize,
    inner: Mutex<CacheInner>,
}

impl Default for EtagCache {
    fn default() -> Self {
        Self::new(DEFAULT_ETAG_MAX_ENTRIES, DEFAULT_ETAG_MAX_BYTES)
    }
}

impl fmt::Debug for EtagCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("EtagCache")
            .field("entries", &guard.entries.len())
            .field("total_bytes", &guard.total_bytes)
            .field("max_entries", &self.max_entries)
            .field("max_bytes", &self.max_bytes)
            .finish()
    }
}

impl EtagCache {
    /// Creates an LRU ETag cache bounded by `max_entries` and `max_bytes`.
    pub fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            max_entries,
            max_bytes,
            inner: Mutex::new(CacheInner {
                entries: LinkedHashMap::new(),
                total_bytes: 0,
            }),
        }
    }

    /// Returns an owned copy of the cached response and marks it as most-recently-used.
    pub fn get(&self, key: &EtagCacheKey) -> Option<CachedResponse> {
        self.get_shared(key).map(|entry| CachedResponse {
            etag: entry.etag,
            body: entry.body.to_vec(),
        })
    }

    pub(crate) fn get_shared(&self, key: &EtagCacheKey) -> Option<SharedCachedResponse> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.entries.to_back(key).cloned()
    }

    /// Inserts or replaces an entry, evicting least-recently-used entries to stay within bounds.
    pub fn insert(&self, key: EtagCacheKey, etag: String, body: Vec<u8>) {
        if self.max_entries == 0 || self.max_bytes == 0 {
            return;
        }
        let entry_bytes = etag.len().saturating_add(body.len());
        if entry_bytes > self.max_bytes {
            self.remove(&key);
            return;
        }
        let entry = SharedCachedResponse {
            etag,
            body: body.into(),
        };

        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::remove_locked(&mut inner, &key);

        inner.total_bytes = inner.total_bytes.saturating_add(entry_bytes);
        inner.entries.insert(key, entry);

        while inner.entries.len() > self.max_entries || inner.total_bytes > self.max_bytes {
            let Some((_, removed)) = inner.entries.pop_front() else {
                break;
            };
            inner.total_bytes = inner.total_bytes.saturating_sub(removed.byte_len());
        }
    }

    /// Removes an entry from the cache.
    pub fn remove(&self, key: &EtagCacheKey) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::remove_locked(&mut inner, key);
    }

    /// Clears all entries from the cache.
    pub fn clear(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.entries.clear();
        inner.total_bytes = 0;
    }

    /// Returns the number of cached entries.
    pub fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .len()
    }

    /// Returns `true` if the cache holds no entries.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the total byte footprint of cached ETags and bodies.
    pub fn total_bytes(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .total_bytes
    }

    fn remove_locked(inner: &mut CacheInner, key: &EtagCacheKey) {
        if let Some(removed) = inner.entries.remove(key) {
            inner.total_bytes = inner.total_bytes.saturating_sub(removed.byte_len());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_cache_hits_borrow_one_allocation_across_eviction() {
        let cache = EtagCache::new(1, 1024);
        let key = EtagCacheKey::new(AuthScope::named("installation"), "/items");
        cache.insert(key.clone(), "\"v1\"".into(), b"[1]".to_vec());
        let first = cache.get_shared(&key).unwrap();
        let second = cache.get_shared(&key).unwrap();
        assert!(Arc::ptr_eq(&first.body, &second.body));

        cache.clear();
        assert!(cache.get(&key).is_none());
        assert_eq!(first.body.as_ref(), b"[1]");
    }
}
