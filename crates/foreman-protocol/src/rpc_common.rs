//! Shared JSON-RPC error codes, common strict parameter structs, and deserialization helpers.

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::rpc::RpcError;
use crate::types::PeerRole;

pub const ERR_FORBIDDEN: &str = "forbidden";
pub const ERR_UNKNOWN_OP: &str = "unknown_op";
pub const ERR_INVALID_PARAMS: &str = "invalid_params";
pub const ERR_NOT_FOUND: &str = "not_found";
pub const ERR_CONCURRENCY_LIMIT: &str = "concurrency_limit";
pub const ERR_JOB_CONFLICT: &str = "job_conflict";
pub const ERR_SHUTTING_DOWN: &str = "shutting_down";
pub const ERR_INTERNAL: &str = "internal_error";
pub const ERR_BROKER_ERROR: &str = "broker_error";
pub const ERR_GITHUB_ERROR: &str = "github_error";
/// GitHub's quota is exhausted. The error's `retry_at` says when it resets.
pub const ERR_RATE_LIMITED: &str = "rate_limited";
pub const ERR_OUTSIDE_GOAL: &str = "outside_goal";
/// Refused because the daemon runs with `disable_auto_merge`.
pub const ERR_PR_ONLY: &str = "pr_only";

/// Empty strict parameter object rejecting any unexpected fields.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EmptyParams {}

/// Acknowledgement that a sidecar sends before it drains and exits for a `*.restart` request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestartAck {
    pub ok: bool,
    pub pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<Uuid>,
}

impl RestartAck {
    /// Accepts a parameterless `op` from the founder peer and refuses every other peer.
    pub fn authorize(role: Option<PeerRole>, op: &str, params: Value) -> Result<Self, RpcError> {
        if role != Some(PeerRole::Founder) {
            return Err(RpcError::new(
                ERR_FORBIDDEN,
                format!("{op} requires the founder peer"),
            ));
        }
        parse_empty_params(params, op)?;
        Ok(Self {
            ok: true,
            pid: std::process::id(),
            generation: None,
        })
    }
}

/// Strict parameter object carrying a single `job_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobIdParams {
    pub job_id: String,
}

/// Strict parameter object for cancelling a job by `job_id` or `(repo, pr)`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CancelParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Strictly deserializes JSON-RPC `params` into `T`, mapping decode errors to `ERR_INVALID_PARAMS`.
pub fn parse_strict_params<T: DeserializeOwned>(params: Value, label: &str) -> Result<T, RpcError> {
    serde_json::from_value(params)
        .map_err(|err| RpcError::new(ERR_INVALID_PARAMS, format!("invalid {label} params: {err}")))
}

/// Strictly deserializes JSON-RPC `params`, treating JSON `null` as an empty object `{}`.
pub fn parse_strict_or_empty<T: DeserializeOwned>(
    params: Value,
    label: &str,
) -> Result<T, RpcError> {
    let val = if params.is_null() { json!({}) } else { params };
    parse_strict_params(val, label)
}

/// Validates that `params` is either JSON `null` or an empty object `{}`.
pub fn parse_empty_params(params: Value, label: &str) -> Result<(), RpcError> {
    let _: EmptyParams = parse_strict_or_empty(params, label)?;
    Ok(())
}
