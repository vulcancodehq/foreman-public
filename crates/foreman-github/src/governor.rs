//! GitHub rate-limit governor for fixed-window headers, in-flight permits, priority reserves,
//! and per-scope secondary backoff and mutation pacing.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::ops::Bound::{Excluded, Unbounded};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use http::HeaderMap;
use serde::{Deserialize, Serialize};

use crate::clock::{Clock, Sleeper, SystemClock, TokioSleeper};
use crate::error::{GitHubError, RateLimitReason, Result};
use crate::etag::AuthScope;

/// Default reserve thresholds for [`RateLimitBucket::Core`] (limit 5000/hr).
pub const DEFAULT_CORE_RESERVES: BucketReserves = BucketReserves {
    normal: 250,
    background: 750,
};

/// Default reserve thresholds for [`RateLimitBucket::Graphql`] (limit 5000 pts/hr).
pub const DEFAULT_GRAPHQL_RESERVES: BucketReserves = BucketReserves {
    normal: 250,
    background: 750,
};

/// Default reserve thresholds for [`RateLimitBucket::Search`] (limit 30/min).
pub const DEFAULT_SEARCH_RESERVES: BucketReserves = BucketReserves {
    normal: 3,
    background: 8,
};

/// Default reserve thresholds for [`RateLimitBucket::CodeSearch`] (limit 10/min).
pub const DEFAULT_CODE_SEARCH_RESERVES: BucketReserves = BucketReserves {
    normal: 1,
    background: 3,
};

/// Default reserve thresholds for [`RateLimitBucket::AppTokens`].
pub const DEFAULT_APP_TOKENS_RESERVES: BucketReserves = BucketReserves {
    normal: 50,
    background: 150,
};

/// Default reserve threshold for [`Priority::Normal`] traffic on [`RateLimitBucket::Core`].
pub const DEFAULT_NORMAL_RESERVE: u32 = DEFAULT_CORE_RESERVES.normal;

/// Default reserve threshold for [`Priority::Background`] traffic on [`RateLimitBucket::Core`].
pub const DEFAULT_BACKGROUND_RESERVE: u32 = DEFAULT_CORE_RESERVES.background;

/// Default minimum spacing between mutating requests (`POST`/`PATCH`/`PUT`/`DELETE`).
pub const DEFAULT_MUTATION_SPACING: Duration = Duration::from_secs(1);

/// Default fallback backoff when a secondary rate-limit response omits `Retry-After`.
pub const DEFAULT_SECONDARY_BACKOFF: Duration = Duration::from_secs(60);

/// Default TTL after which idle `tok:*` bearer-token scopes are evicted from the governor (2 hours).
pub const DEFAULT_TOKEN_SCOPE_TTL: Duration = Duration::from_secs(2 * 60 * 60);

/// Default maximum number of distinct `tok:*` bearer-token scopes tracked concurrently.
pub const DEFAULT_MAX_TOKEN_SCOPES: usize = 256;

/// GitHub API rate-limit resource bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RateLimitBucket {
    Core,
    Graphql,
    Search,
    CodeSearch,
    AppTokens,
}

impl RateLimitBucket {
    /// All tracked buckets in deterministic order.
    pub const ALL: [RateLimitBucket; 5] = [
        RateLimitBucket::Core,
        RateLimitBucket::Graphql,
        RateLimitBucket::Search,
        RateLimitBucket::CodeSearch,
        RateLimitBucket::AppTokens,
    ];

    /// Parses GitHub's `x-ratelimit-resource` header value when it maps to a tracked bucket.
    pub fn from_resource_header(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "core" => Some(Self::Core),
            "graphql" => Some(Self::Graphql),
            "search" => Some(Self::Search),
            "code_search" => Some(Self::CodeSearch),
            "app_tokens" => Some(Self::AppTokens),
            _ => None,
        }
    }

    /// Infers the default bucket from a relative API path.
    pub fn infer_from_path(path: &str) -> Self {
        let trimmed = path.trim_start_matches('/');
        let path_only = trimmed.split('?').next().unwrap_or(trimmed);
        if path_only == "graphql"
            || path_only.starts_with("graphql/")
            || path_only == "api/graphql"
            || path_only.ends_with("/graphql")
        {
            Self::Graphql
        } else if path_only == "search/code" || path_only.starts_with("search/code/") {
            Self::CodeSearch
        } else if path_only == "search" || path_only.starts_with("search/") {
            Self::Search
        } else if path_only.starts_with("app/installations/")
            && path_only.ends_with("/access_tokens")
        {
            Self::AppTokens
        } else {
            Self::Core
        }
    }
}

/// Request priority lane governing reserve deferral.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Priority {
    /// Merges, webhooks, check gates, and capability/installation token mints.
    /// Proceeds unless hard-exhausted (`remaining == 0`) or secondary-limited.
    Critical,
    /// Lane launches, reviews, PR writes, and GraphQL mutations.
    /// Defers when remaining drops below the bucket's effective `normal` reserve.
    Normal,
    /// Speculative syncs and baseline refreshes.
    /// Yields cleanly when remaining drops below the bucket's effective `background` reserve.
    Background,
}

/// Priority reserve thresholds for a single [`RateLimitBucket`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BucketReserves {
    /// Primary quota floor below which [`Priority::Normal`] defers.
    pub normal: u32,
    /// Primary quota floor below which [`Priority::Background`] defers.
    pub background: u32,
}

/// Configuration for [`RateLimitGovernor`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GovernorConfig {
    /// Reserve thresholds for [`RateLimitBucket::Core`].
    pub core_reserves: BucketReserves,
    /// Reserve thresholds for [`RateLimitBucket::Graphql`].
    pub graphql_reserves: BucketReserves,
    /// Reserve thresholds for [`RateLimitBucket::Search`].
    pub search_reserves: BucketReserves,
    /// Reserve thresholds for [`RateLimitBucket::CodeSearch`].
    pub code_search_reserves: BucketReserves,
    /// Reserve thresholds for [`RateLimitBucket::AppTokens`].
    pub app_tokens_reserves: BucketReserves,
    /// Minimum spacing between mutating requests for the same authentication identity.
    pub mutation_spacing: Duration,
    /// Backoff applied when a `403`/`429` secondary limit omits `Retry-After`.
    pub default_secondary_backoff: Duration,
    /// Idle TTL for rotating `tok:*` bearer-token scopes before eviction.
    pub token_scope_ttl: Duration,
    /// Maximum number of concurrent `tok:*` bearer-token scopes retained in memory.
    pub max_token_scopes: usize,
}

impl Default for GovernorConfig {
    fn default() -> Self {
        Self {
            core_reserves: DEFAULT_CORE_RESERVES,
            graphql_reserves: DEFAULT_GRAPHQL_RESERVES,
            search_reserves: DEFAULT_SEARCH_RESERVES,
            code_search_reserves: DEFAULT_CODE_SEARCH_RESERVES,
            app_tokens_reserves: DEFAULT_APP_TOKENS_RESERVES,
            mutation_spacing: DEFAULT_MUTATION_SPACING,
            default_secondary_backoff: DEFAULT_SECONDARY_BACKOFF,
            token_scope_ttl: DEFAULT_TOKEN_SCOPE_TTL,
            max_token_scopes: DEFAULT_MAX_TOKEN_SCOPES,
        }
    }
}

impl GovernorConfig {
    /// Returns the configured reserve thresholds for `bucket`.
    pub fn reserves_for(&self, bucket: RateLimitBucket) -> BucketReserves {
        match bucket {
            RateLimitBucket::Core => self.core_reserves,
            RateLimitBucket::Graphql => self.graphql_reserves,
            RateLimitBucket::Search => self.search_reserves,
            RateLimitBucket::CodeSearch => self.code_search_reserves,
            RateLimitBucket::AppTokens => self.app_tokens_reserves,
        }
    }
}

/// Telemetry snapshot for a single `(auth_scope, bucket)` quota state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BucketSnapshot {
    pub bucket: RateLimitBucket,
    pub limit: Option<u32>,
    pub remaining: Option<u32>,
    pub in_flight: u32,
    pub reset_at: Option<DateTime<Utc>>,
    pub secondary_retry_until: Option<DateTime<Utc>>,
    pub observed_at: Option<DateTime<Utc>>,
    pub requests_allowed: u64,
    pub requests_deferred: u64,
    pub secondary_limits_hit: u64,
}

/// Point-in-time telemetry snapshot across buckets and authentication scopes
/// for `foreman-brokerd` / `foremand`.
///
/// Scope keys are opaque [`AuthScope`] identifiers (e.g. SHA-256 digests), never raw tokens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RateLimitSnapshot {
    pub captured_at: DateTime<Utc>,
    /// Summary bucket telemetry (exact for `snapshot_for(scope)`, or worst-case remaining
    /// across observed scopes for global `snapshot()`).
    pub buckets: BTreeMap<RateLimitBucket, BucketSnapshot>,
    /// Per-authentication-scope bucket telemetry.
    pub scopes: BTreeMap<String, BTreeMap<RateLimitBucket, BucketSnapshot>>,
}

#[derive(Debug, Default, Clone)]
struct BucketState {
    limit: Option<u32>,
    remaining: Option<u32>,
    in_flight: u32,
    reset_at: Option<DateTime<Utc>>,
    observed_at: Option<DateTime<Utc>>,
    requests_allowed: u64,
    requests_deferred: u64,
    secondary_limits_hit: u64,
}

impl BucketState {
    fn check_quota(
        &mut self,
        bucket: RateLimitBucket,
        priority: Priority,
        reserves: BucketReserves,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let (Some(remaining), Some(reset_at)) = (self.remaining, self.reset_at) else {
            return Ok(());
        };
        if reset_at <= now {
            return Ok(());
        }

        let remaining = remaining.saturating_sub(self.in_flight);
        let configured = match priority {
            Priority::Critical => 0,
            Priority::Normal => reserves.normal,
            Priority::Background => reserves.background,
        };
        let reserve = effective_reserve(configured, priority, self.limit);
        let reason = if remaining == 0 {
            RateLimitReason::PrimaryExhausted
        } else if remaining < reserve {
            RateLimitReason::ReserveThreshold { remaining, reserve }
        } else {
            return Ok(());
        };
        self.requests_deferred += 1;
        Err(GitHubError::RateLimited {
            bucket,
            priority,
            retry_at: reset_at,
            reason,
        })
    }
}

#[derive(Debug, Default)]
struct SecondaryState {
    retry_until: Option<DateTime<Utc>>,
    mutation_ready_at: Option<DateTime<Utc>>,
    mutation_reservations: BTreeSet<DateTime<Utc>>,
    secondary_limits_hit: u64,
}

impl SecondaryState {
    fn first_free_slot(&self, mut slot: DateTime<Utc>, spacing: chrono::Duration) -> DateTime<Utc> {
        let lower = slot.checked_sub_signed(spacing).map_or(Unbounded, Excluded);
        for &reserved in self.mutation_reservations.range((lower, Unbounded)) {
            if reserved - slot >= spacing {
                break;
            }
            slot = reserved + spacing;
        }
        slot
    }
}

struct MutationReservation<'a> {
    governor: &'a Mutex<GovernorState>,
    auth_scope: &'a AuthScope,
    slot: Option<DateTime<Utc>>,
}

impl MutationReservation<'_> {
    fn release(&mut self, secondary: &mut SecondaryState) {
        if let Some(slot) = self.slot.take() {
            secondary.mutation_reservations.remove(&slot);
        }
    }

    fn wait_or_admit(
        &mut self,
        secondary: &mut SecondaryState,
        now: DateTime<Utc>,
        spacing: chrono::Duration,
    ) -> Option<Duration> {
        let ready_at = secondary.mutation_ready_at;
        let slot = match self.slot {
            Some(slot) if ready_at.is_none_or(|ready| slot >= ready) => slot,
            _ => {
                self.release(secondary);
                let earliest = ready_at.map_or(now, |ready| now.max(ready));
                let slot = secondary.first_free_slot(earliest, spacing);
                if slot > now {
                    secondary.mutation_reservations.insert(slot);
                    self.slot = Some(slot);
                }
                slot
            }
        };
        if let Some(wait) = wait_until(slot, now) {
            return Some(wait);
        }
        self.release(secondary);
        secondary.mutation_ready_at = Some(now + spacing);
        None
    }
}

impl Drop for MutationReservation<'_> {
    fn drop(&mut self) {
        if self.slot.is_some() {
            let mut state = self.governor.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(secondary) = state.secondary.get_mut(self.auth_scope) {
                self.release(secondary);
            }
        }
    }
}

#[derive(Debug)]
struct GovernorState {
    /// Primary quota state isolated per `(AuthScope, RateLimitBucket)`.
    buckets: BTreeMap<(AuthScope, RateLimitBucket), BucketState>,
    /// Secondary rate-limit gate and mutation pacer shared across all buckets for an `AuthScope`.
    secondary: BTreeMap<AuthScope, SecondaryState>,
    /// Last-seen timestamp for ephemeral `tok:*` scopes so rotating tokens are bounded.
    token_last_seen: BTreeMap<AuthScope, DateTime<Utc>>,
    token_scope_ttl: Duration,
    max_token_scopes: usize,
}

impl GovernorState {
    fn new(token_scope_ttl: Duration, max_token_scopes: usize) -> Self {
        Self {
            buckets: BTreeMap::new(),
            secondary: BTreeMap::new(),
            token_last_seen: BTreeMap::new(),
            token_scope_ttl,
            max_token_scopes: max_token_scopes.max(1),
        }
    }
}

/// RAII in-flight permit guard returned by [`RateLimitGovernor::acquire`].
///
/// Tracks an admitted request against `in_flight` until either
/// [`PermitGuard::complete_with_headers`] reconciles response headers atomically or the guard
/// is dropped (on error/cancellation).
pub struct PermitGuard {
    state: Arc<Mutex<GovernorState>>,
    clock: Arc<dyn Clock>,
    auth_scope: AuthScope,
    bucket: RateLimitBucket,
    released: bool,
}

impl fmt::Debug for PermitGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PermitGuard")
            .field("auth_scope", &self.auth_scope)
            .field("bucket", &self.bucket)
            .field("released", &self.released)
            .finish()
    }
}

impl PermitGuard {
    /// Atomically releases this in-flight permit and reconciles `x-ratelimit-*` headers
    /// under a single lock acquisition so concurrent callers cannot observe stale quota.
    pub fn complete_with_headers(mut self, headers: &HeaderMap) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !self.released {
            self.released = true;
            if let Some(bucket_state) = guard
                .buckets
                .get_mut(&(self.auth_scope.clone(), self.bucket))
            {
                bucket_state.in_flight = bucket_state.in_flight.saturating_sub(1);
            }
        }
        apply_response_headers_locked(
            &mut guard,
            &self.auth_scope,
            self.bucket,
            headers,
            self.clock.now(),
        );
    }

    /// Explicitly releases the in-flight permit without updating response headers.
    pub fn release(mut self) {
        self.release_inner();
    }

    fn release_inner(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(bucket_state) = guard
            .buckets
            .get_mut(&(self.auth_scope.clone(), self.bucket))
        {
            bucket_state.in_flight = bucket_state.in_flight.saturating_sub(1);
        }
    }
}

impl Drop for PermitGuard {
    fn drop(&mut self) {
        self.release_inner();
    }
}

/// Priority-aware primary and secondary rate-limit governor.
///
/// - Primary quota is tracked independently per `(AuthScope, RateLimitBucket)`.
/// - In-flight requests are deducted from `remaining` via [`PermitGuard`] until headers return.
/// - Secondary rate-limit backoffs (`Retry-After`) and mutation pacing are shared across all
///   API buckets for the same [`AuthScope`] while keeping distinct credentials isolated.
pub struct RateLimitGovernor {
    config: GovernorConfig,
    clock: Arc<dyn Clock>,
    sleeper: Arc<dyn Sleeper>,
    state: Arc<Mutex<GovernorState>>,
}

impl fmt::Debug for RateLimitGovernor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RateLimitGovernor")
            .field("config", &self.config)
            .field("snapshot", &self.snapshot())
            .finish()
    }
}

impl Default for RateLimitGovernor {
    fn default() -> Self {
        Self::new(
            GovernorConfig::default(),
            Arc::new(SystemClock),
            Arc::new(TokioSleeper),
        )
    }
}

impl RateLimitGovernor {
    /// Creates a new governor with explicit configuration, clock, and sleeper.
    pub fn new(config: GovernorConfig, clock: Arc<dyn Clock>, sleeper: Arc<dyn Sleeper>) -> Self {
        let state = GovernorState::new(config.token_scope_ttl, config.max_token_scopes);
        Self {
            config,
            clock,
            sleeper,
            state: Arc::new(Mutex::new(state)),
        }
    }

    /// Returns the governor configuration.
    pub fn config(&self) -> &GovernorConfig {
        &self.config
    }

    /// Returns the current timestamp from the governor's injected [`Clock`].
    pub fn now(&self) -> DateTime<Utc> {
        self.clock.now()
    }

    /// Acquires an in-flight [`PermitGuard`] to issue a GitHub API request for `auth_scope` on
    /// `bucket` at `priority`.
    ///
    /// - Sleeps via the injected [`Sleeper`] when a shared secondary rate-limit window is active
    ///   for `auth_scope` (across all buckets). Any previously reserved mutation slot is cleared
    ///   and freshly rescheduled after waking so queued mutations never burst simultaneously.
    /// - Evaluates `effective_remaining = remaining.saturating_sub(in_flight)` and defers with
    ///   [`GitHubError::RateLimited`] when below the bucket's effective reserve (clamped against
    ///   observed `limit`) or when hard-exhausted (`effective_remaining == 0`).
    /// - Paces mutating requests (`is_mutation = true`) using `mutation_spacing` for `auth_scope`.
    pub async fn acquire(
        &self,
        auth_scope: &AuthScope,
        bucket: RateLimitBucket,
        priority: Priority,
        is_mutation: bool,
    ) -> Result<PermitGuard> {
        let mut reservation = MutationReservation {
            governor: &self.state,
            auth_scope,
            slot: None,
        };
        let spacing = chrono::Duration::from_std(self.config.mutation_spacing)
            .unwrap_or_else(|_| chrono::Duration::seconds(1));

        loop {
            let wait = {
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let now = self.clock.now();
                touch_and_evict_token_scopes_locked(&mut guard, auth_scope, now);
                let GovernorState {
                    secondary, buckets, ..
                } = &mut *guard;
                let secondary = secondary.entry(auth_scope.clone()).or_default();

                if let Some(wait) = secondary
                    .retry_until
                    .and_then(|until| wait_until(until, now))
                {
                    reservation.release(secondary);
                    wait
                } else {
                    secondary.retry_until = None;
                    buckets
                        .entry((auth_scope.clone(), bucket))
                        .or_default()
                        .check_quota(bucket, priority, self.config.reserves_for(bucket), now)?;

                    if is_mutation
                        && !spacing.is_zero()
                        && let Some(wait) = reservation.wait_or_admit(secondary, now, spacing)
                    {
                        wait
                    } else {
                        return Ok(grant_permit_locked(
                            &mut guard,
                            &self.state,
                            &self.clock,
                            auth_scope,
                            bucket,
                        ));
                    }
                }
            };
            self.sleeper.sleep(wait).await;
        }
    }

    /// Updates bucket quota telemetry for `auth_scope` from GitHub `x-ratelimit-*` response headers.
    pub fn record_response_headers(
        &self,
        auth_scope: &AuthScope,
        default_bucket: RateLimitBucket,
        headers: &HeaderMap,
    ) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        apply_response_headers_locked(
            &mut guard,
            auth_scope,
            default_bucket,
            headers,
            self.clock.now(),
        );
    }

    /// Records a secondary rate-limit hit (`403`/`429`) for `auth_scope` and opens the shared
    /// retry gate across ALL buckets for that credential.
    pub fn record_secondary_limit(
        &self,
        auth_scope: &AuthScope,
        bucket: RateLimitBucket,
        retry_after: Option<Duration>,
    ) -> (Duration, DateTime<Utc>) {
        let effective_wait = retry_after.unwrap_or(self.config.default_secondary_backoff);
        let now = self.clock.now();
        let delta = chrono::Duration::from_std(effective_wait)
            .unwrap_or_else(|_| chrono::Duration::seconds(60));
        let retry_at = now + delta;

        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        touch_and_evict_token_scopes_locked(&mut guard, auth_scope, now);

        let sec = guard.secondary.entry(auth_scope.clone()).or_default();
        sec.secondary_limits_hit += 1;
        sec.retry_until = Some(sec.retry_until.map_or(retry_at, |cur| cur.max(retry_at)));

        let bucket_state = guard
            .buckets
            .entry((auth_scope.clone(), bucket))
            .or_default();
        bucket_state.secondary_limits_hit += 1;
        bucket_state.observed_at = Some(now);

        (effective_wait, retry_at)
    }

    /// Parses an HTTP `Retry-After` header (integer delta seconds or RFC 9110 HTTP-date:
    /// IMF-fixdate, RFC 850, or ANSI C's `asctime()`).
    pub fn parse_retry_after(headers: &HeaderMap, now: DateTime<Utc>) -> Option<Duration> {
        let raw = headers.get("retry-after")?.to_str().ok()?.trim();
        if let Ok(secs) = raw.parse::<u64>() {
            return Some(Duration::from_secs(secs));
        }
        if let Ok(sys_time) = httpdate::parse_http_date(raw) {
            let utc = DateTime::<Utc>::from(sys_time);
            let wait = (utc - now).to_std().unwrap_or(Duration::ZERO);
            return Some(wait);
        }
        None
    }

    /// Returns a point-in-time [`RateLimitSnapshot`] across all authentication scopes and buckets.
    pub fn snapshot(&self) -> RateLimitSnapshot {
        let now = self.clock.now();
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());

        let mut all_scopes = std::collections::BTreeSet::new();
        for (scope, _) in guard.buckets.keys() {
            all_scopes.insert(scope.clone());
        }
        for scope in guard.secondary.keys() {
            all_scopes.insert(scope.clone());
        }

        let mut scopes = BTreeMap::new();
        for scope in &all_scopes {
            scopes.insert(
                scope.as_str().to_owned(),
                build_scope_buckets(&guard, scope, now),
            );
        }

        let mut summary = BTreeMap::new();
        for bucket in RateLimitBucket::ALL {
            summary.insert(bucket, aggregate_bucket_snapshot(&scopes, bucket));
        }

        RateLimitSnapshot {
            captured_at: now,
            buckets: summary,
            scopes,
        }
    }

    /// Returns a point-in-time [`RateLimitSnapshot`] scoped strictly to `auth_scope`.
    pub fn snapshot_for(&self, auth_scope: &AuthScope) -> RateLimitSnapshot {
        let now = self.clock.now();
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let buckets = build_scope_buckets(&guard, auth_scope, now);
        let mut scopes = BTreeMap::new();
        scopes.insert(auth_scope.as_str().to_owned(), buckets.clone());
        RateLimitSnapshot {
            captured_at: now,
            buckets,
            scopes,
        }
    }
}

fn wait_until(deadline: DateTime<Utc>, now: DateTime<Utc>) -> Option<Duration> {
    (deadline - now)
        .to_std()
        .ok()
        .filter(|wait| !wait.is_zero())
}

fn grant_permit_locked(
    guard: &mut GovernorState,
    state_arc: &Arc<Mutex<GovernorState>>,
    clock: &Arc<dyn Clock>,
    auth_scope: &AuthScope,
    bucket: RateLimitBucket,
) -> PermitGuard {
    let bucket_state = guard
        .buckets
        .entry((auth_scope.clone(), bucket))
        .or_default();
    bucket_state.in_flight = bucket_state.in_flight.saturating_add(1);
    bucket_state.requests_allowed += 1;
    PermitGuard {
        state: Arc::clone(state_arc),
        clock: Arc::clone(clock),
        auth_scope: auth_scope.clone(),
        bucket,
        released: false,
    }
}

fn is_token_scope(scope: &AuthScope) -> bool {
    scope.as_str().starts_with("tok:")
}

fn scope_has_in_flight(guard: &GovernorState, scope: &AuthScope) -> bool {
    RateLimitBucket::ALL.iter().any(|&bucket| {
        guard
            .buckets
            .get(&(scope.clone(), bucket))
            .is_some_and(|st| st.in_flight > 0)
    })
}

fn scope_has_active_gate(guard: &GovernorState, scope: &AuthScope, now: DateTime<Utc>) -> bool {
    guard.secondary.get(scope).is_some_and(|sec| {
        sec.retry_until.is_some_and(|until| until > now)
            || sec.mutation_ready_at.is_some_and(|ready| ready > now)
            || !sec.mutation_reservations.is_empty()
    })
}

fn scope_is_pinned(guard: &GovernorState, scope: &AuthScope, now: DateTime<Utc>) -> bool {
    scope_has_in_flight(guard, scope) || scope_has_active_gate(guard, scope, now)
}

fn remove_scope_locked(guard: &mut GovernorState, scope: &AuthScope) {
    guard.token_last_seen.remove(scope);
    guard.secondary.remove(scope);
    for bucket in RateLimitBucket::ALL {
        guard.buckets.remove(&(scope.clone(), bucket));
    }
}

fn touch_and_evict_token_scopes_locked(
    guard: &mut GovernorState,
    active_scope: &AuthScope,
    now: DateTime<Utc>,
) {
    if is_token_scope(active_scope) {
        guard.token_last_seen.insert(active_scope.clone(), now);
    }
    if guard.token_last_seen.is_empty() {
        return;
    }

    let ttl = chrono::Duration::from_std(guard.token_scope_ttl)
        .unwrap_or_else(|_| chrono::Duration::hours(2));
    let cutoff = now - ttl;
    let expired: Vec<AuthScope> = guard
        .token_last_seen
        .iter()
        .filter(|(scope, last_seen)| {
            *scope != active_scope && **last_seen <= cutoff && !scope_is_pinned(guard, scope, now)
        })
        .map(|(scope, _)| scope.clone())
        .collect();
    for scope in expired {
        remove_scope_locked(guard, &scope);
    }

    if guard.token_last_seen.len() > guard.max_token_scopes {
        let excess = guard.token_last_seen.len() - guard.max_token_scopes;
        let mut candidates: Vec<(DateTime<Utc>, AuthScope)> = guard
            .token_last_seen
            .iter()
            .filter(|(scope, _)| *scope != active_scope && !scope_is_pinned(guard, scope, now))
            .map(|(scope, &last_seen)| (last_seen, scope.clone()))
            .collect();
        candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        for (_, scope) in candidates.into_iter().take(excess) {
            remove_scope_locked(guard, &scope);
        }
    }
}

fn apply_response_headers_locked(
    guard: &mut GovernorState,
    auth_scope: &AuthScope,
    default_bucket: RateLimitBucket,
    headers: &HeaderMap,
    now: DateTime<Utc>,
) {
    touch_and_evict_token_scopes_locked(guard, auth_scope, now);
    let bucket = headers
        .get("x-ratelimit-resource")
        .and_then(|v| v.to_str().ok())
        .and_then(RateLimitBucket::from_resource_header)
        .unwrap_or(default_bucket);

    let limit = parse_header::<u32>(headers, "x-ratelimit-limit");
    let remaining = parse_header::<u32>(headers, "x-ratelimit-remaining");
    let reset_at = parse_header::<i64>(headers, "x-ratelimit-reset")
        .and_then(|secs| DateTime::from_timestamp(secs, 0));

    if limit.is_none() && remaining.is_none() && reset_at.is_none() {
        return;
    }

    let state = guard
        .buckets
        .entry((auth_scope.clone(), bucket))
        .or_default();

    if let (Some(cur_reset), Some(obs_reset)) = (state.reset_at, reset_at)
        && obs_reset < cur_reset
    {
        return;
    }

    let same_window = match (state.reset_at, reset_at) {
        (Some(cur_reset), Some(obs_reset)) => obs_reset == cur_reset,
        (Some(cur_reset), None) => cur_reset > now,
        (None, _) => false,
    };

    if !same_window && let Some(obs_reset) = reset_at {
        state.reset_at = Some(obs_reset);
    }
    if let Some(v) = limit {
        state.limit = Some(v);
    }
    if same_window {
        if let Some(obs_rem) = remaining {
            state.remaining = Some(state.remaining.map_or(obs_rem, |cur| cur.min(obs_rem)));
        }
        state.observed_at = Some(state.observed_at.map_or(now, |cur| cur.max(now)));
    } else {
        if let Some(obs_rem) = remaining {
            state.remaining = Some(obs_rem);
        }
        state.observed_at = Some(now);
    }
}

/// Clamps configured reserve thresholds against the observed `limit` so small-quota endpoints
/// (e.g. Search 30/min or unauthenticated 60/hr) never have reserves >= their full limit.
fn effective_reserve(configured: u32, priority: Priority, limit: Option<u32>) -> u32 {
    match limit {
        Some(0) => 0,
        Some(l) if configured >= l => match priority {
            Priority::Critical => 0,
            Priority::Normal => (l / 10).min(l.saturating_sub(1)),
            Priority::Background => (l / 4).min(l.saturating_sub(1)),
        },
        _ => configured,
    }
}

fn build_scope_buckets(
    guard: &GovernorState,
    auth_scope: &AuthScope,
    now: DateTime<Utc>,
) -> BTreeMap<RateLimitBucket, BucketSnapshot> {
    let secondary_retry_until = guard
        .secondary
        .get(auth_scope)
        .and_then(|sec| sec.retry_until)
        .filter(|&until| until > now);

    let mut out = BTreeMap::new();
    for bucket in RateLimitBucket::ALL {
        let state = guard
            .buckets
            .get(&(auth_scope.clone(), bucket))
            .cloned()
            .unwrap_or_default();
        out.insert(
            bucket,
            BucketSnapshot {
                bucket,
                limit: state.limit,
                remaining: state.remaining,
                in_flight: state.in_flight,
                reset_at: state.reset_at,
                secondary_retry_until,
                observed_at: state.observed_at,
                requests_allowed: state.requests_allowed,
                requests_deferred: state.requests_deferred,
                secondary_limits_hit: state.secondary_limits_hit,
            },
        );
    }
    out
}

fn aggregate_bucket_snapshot(
    scopes: &BTreeMap<String, BTreeMap<RateLimitBucket, BucketSnapshot>>,
    bucket: RateLimitBucket,
) -> BucketSnapshot {
    let mut agg = BucketSnapshot {
        bucket,
        limit: None,
        remaining: None,
        in_flight: 0,
        reset_at: None,
        secondary_retry_until: None,
        observed_at: None,
        requests_allowed: 0,
        requests_deferred: 0,
        secondary_limits_hit: 0,
    };

    for scope_map in scopes.values() {
        let Some(entry) = scope_map.get(&bucket) else {
            continue;
        };
        agg.in_flight = agg.in_flight.saturating_add(entry.in_flight);
        agg.requests_allowed = agg.requests_allowed.saturating_add(entry.requests_allowed);
        agg.requests_deferred = agg
            .requests_deferred
            .saturating_add(entry.requests_deferred);
        agg.secondary_limits_hit = agg
            .secondary_limits_hit
            .saturating_add(entry.secondary_limits_hit);

        if let Some(until) = entry.secondary_retry_until {
            agg.secondary_retry_until =
                Some(agg.secondary_retry_until.map_or(until, |c| c.max(until)));
        }
        if let Some(obs) = entry.observed_at {
            agg.observed_at = Some(agg.observed_at.map_or(obs, |c| c.max(obs)));
        }

        if let Some(rem) = entry.remaining {
            let take = agg.remaining.is_none_or(|cur| rem < cur);
            if take {
                agg.remaining = Some(rem);
                agg.limit = entry.limit;
                agg.reset_at = entry.reset_at;
            }
        } else if agg.limit.is_none() && entry.limit.is_some() {
            agg.limit = entry.limit;
            agg.reset_at = entry.reset_at;
        }
    }

    agg
}

pub(crate) fn parse_header<T: FromStr>(headers: &HeaderMap, name: &str) -> Option<T> {
    headers.get(name)?.to_str().ok()?.trim().parse().ok()
}
