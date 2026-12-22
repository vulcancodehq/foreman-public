//! Typed errors for the native Foreman GitHub client.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::governor::{Priority, RateLimitBucket};

/// Crate-wide result alias.
pub type Result<T> = std::result::Result<T, GitHubError>;

/// Why a request was rejected or deferred by the primary rate-limit governor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RateLimitReason {
    /// Primary quota reached zero before the reset window.
    PrimaryExhausted,
    /// Remaining quota dropped below the priority lane's reserve threshold.
    ReserveThreshold { remaining: u32, reserve: u32 },
}

/// A single error item returned inside a GitHub GraphQL `errors` array.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphQlErrorItem {
    pub message: String,
    #[serde(rename = "type", default)]
    pub error_type: Option<String>,
    #[serde(default)]
    pub path: Option<Vec<serde_json::Value>>,
}

/// Errors produced by [`crate::GitHubClient`], [`crate::AppTokenCache`], and [`crate::RateLimitGovernor`].
///
/// None of these variants ever include bearer tokens, JWTs, or private key PEMs.
#[derive(Debug, Error)]
pub enum GitHubError {
    #[error("invalid GitHub client configuration: {0}")]
    InvalidConfig(String),

    #[error("invalid GitHub request path or URL: {0}")]
    InvalidUrl(String),

    #[error("HTTP transport error: {0}")]
    Transport(#[from] reqwest::Error),

    #[error("JSON codec error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("GitHub API error (HTTP {status}): {message}")]
    Api {
        status: u16,
        message: String,
        body: Option<String>,
    },

    #[error("GitHub unauthorized (HTTP 401): {message}")]
    Unauthorized { message: String },

    #[error("GitHub resource not found (HTTP 404): {message}")]
    NotFound { message: String },

    #[error(
        "GitHub primary rate limit deferred on {bucket:?} (priority={priority:?}, retry_at={retry_at}): {reason:?}"
    )]
    RateLimited {
        bucket: RateLimitBucket,
        priority: Priority,
        retry_at: DateTime<Utc>,
        reason: RateLimitReason,
    },

    #[error(
        "GitHub secondary rate limit hit on {bucket:?} (retry_after={retry_after:?}, retry_at={retry_at})"
    )]
    SecondaryRateLimited {
        bucket: RateLimitBucket,
        retry_after: Duration,
        retry_at: DateTime<Utc>,
    },

    #[error("GitHub GraphQL error: {}", GraphQlErrorsDisplay(.errors))]
    GraphQl { errors: Vec<GraphQlErrorItem> },

    #[error("GitHub GraphQL response omitted `data`")]
    GraphQlEmptyData,

    #[error("stale expectedHeadOid for {repo}@{branch} (expected {expected_head_oid}): {message}")]
    HeadOidMismatch {
        repo: String,
        branch: String,
        expected_head_oid: String,
        message: String,
    },

    #[error("GitHub App JWT signing error: {0}")]
    Jwt(String),

    #[error("invalid GitHub installation token response: {0}")]
    InvalidTokenResponse(String),

    #[error("invalid authenticated GitHub App response: {0}")]
    InvalidAppResponse(&'static str),

    #[error("{0}")]
    Shared(Arc<GitHubError>),
}

impl GitHubError {
    /// Unwraps [`GitHubError::Shared`] layers to inspect the underlying cause.
    pub fn root_cause(&self) -> &GitHubError {
        let mut cur = self;
        while let GitHubError::Shared(inner) = cur {
            cur = inner;
        }
        cur
    }

    /// Returns a status for `Api`, `Unauthorized`, and `NotFound` after unwrapping `Shared`.
    /// All other variants return `None`.
    pub fn status_code(&self) -> Option<u16> {
        match self.root_cause() {
            GitHubError::Unauthorized { .. } => Some(401),
            GitHubError::NotFound { .. } => Some(404),
            GitHubError::Api { status, .. } => Some(*status),
            _ => None,
        }
    }

    /// Returns `true` when the underlying error is a `401 Unauthorized` response.
    pub fn is_unauthorized(&self) -> bool {
        matches!(self.root_cause(), GitHubError::Unauthorized { .. })
    }
}

struct GraphQlErrorsDisplay<'a>(&'a [GraphQlErrorItem]);

impl fmt::Display for GraphQlErrorsDisplay<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (idx, item) in self.0.iter().enumerate() {
            if idx > 0 {
                f.write_str("; ")?;
            }
            if let Some(ref kind) = item.error_type {
                write!(f, "[{kind}] ")?;
            }
            f.write_str(&item.message)?;
        }
        Ok(())
    }
}
