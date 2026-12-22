//! Pure native HTTP/2 GitHub API client, singleflight App token cache, conditional ETag cache,
//! verified signed commit publisher, and priority rate-limit governor for Foreman v2.

pub mod auth;
pub mod client;
pub mod clock;
pub mod commit;
pub mod error;
pub mod etag;
pub mod governor;
mod pagination;

pub use auth::{
    AppCredentials, AppJwtClaims, AppRole, AppTokenCache, DEFAULT_REFRESH_MARGIN,
    InstallationToken, InstallationTokenScope, JWT_EXP_LIFETIME_SECS, JWT_IAT_SKEW_SECS,
    TokenCacheKey, mint_app_jwt,
};
pub use client::{
    DEFAULT_API_BASE_URL, DEFAULT_API_VERSION, DEFAULT_MAX_REDIRECTS,
    DEFAULT_TOKEN_QUOTA_SCOPE_CAPACITY, DEFAULT_USER_AGENT, GitHubClient, GitHubClientBuilder,
    GitHubClientConfig, PaginatedGetRequest, RequestOptions, derive_graphql_url,
};
pub use clock::{Clock, Sleeper, SystemClock, TokioSleeper};
pub use commit::{
    CreateCommitInput, FileAddition, create_commit_on_branch, create_commit_on_branch_with_options,
    create_commit_on_branch_with_priority,
};
pub use error::{GitHubError, GraphQlErrorItem, RateLimitReason, Result};
pub use etag::{
    AuthScope, CacheOutcome, CachedResponse, DEFAULT_ETAG_MAX_BYTES, DEFAULT_ETAG_MAX_ENTRIES,
    EtagCache, EtagCacheKey, normalize_path_and_query,
};
pub use governor::{
    BucketReserves, BucketSnapshot, DEFAULT_APP_TOKENS_RESERVES, DEFAULT_BACKGROUND_RESERVE,
    DEFAULT_CODE_SEARCH_RESERVES, DEFAULT_CORE_RESERVES, DEFAULT_GRAPHQL_RESERVES,
    DEFAULT_MUTATION_SPACING, DEFAULT_NORMAL_RESERVE, DEFAULT_SEARCH_RESERVES,
    DEFAULT_SECONDARY_BACKOFF, GovernorConfig, PermitGuard, Priority, RateLimitBucket,
    RateLimitGovernor, RateLimitSnapshot,
};

pub use secrecy::{ExposeSecret, SecretString};
