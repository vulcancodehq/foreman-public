//! Founder-only reads of lane generations, refinement attempts and closure reviews. Every page,
//! envelope and cursor included, stays within the caller's byte budget, and so does every error.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use foreman_git::RepoSlug;
use foreman_protocol::observability::{
    ERR_PAGE_TOO_SMALL, LaneDetailParams, LaneDetailResult, ListClosureFollowupsResult,
    ListClosureReviewsResult, ListGenerationsParams, ListGenerationsResult,
    ListRefineAttemptsParams, ListRefineAttemptsResult, MAX_GENERATIONS_PAGE,
    MIN_OBSERVABILITY_RESPONSE_BYTES,
};
use foreman_protocol::{
    ERR_NOT_FOUND, MAX_CONTROL_FRAME_BYTES, RpcError, RpcResponse, parse_strict_params,
};
use foreman_store::{
    ClosureFollowupPosition, ClosureReviewPosition, GenerationFilter, GenerationPosition,
    LaneDetailItem, LaneDetailPosition, RefineAttemptPosition,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::warn;
use uuid::Uuid;

use super::{map_err, to_rpc_json, unknown_op};
use crate::core::DaemonCore;
use crate::error::ERR_INVALID_PARAMS;

const DEFAULT_PAGE: u32 = 50;

/// Answers one page of `Store::$list`, whose rows hold every field of the `$position`.
macro_rules! list_rows {
    ($core:expr, $params:expr, $op:expr, $list:ident, $result:ident { $rows:ident },
     $position:ident { $($key:ident),+ }) => {
        async {
            let p: ListRefineAttemptsParams = parse_strict_params($params, $op)?;
            let limit = page_limit(p.limit)?;
            let budget = response_budget(p.max_response_bytes)?;
            let filter = (repo_key(p.repo)?, p.since_ms);
            let (cutoff_ms, after) = list_start($core, p.cursor.as_deref())?;
            let rows = $core.store.$list(filter, cutoff_ms, after, limit + 1).await;
            let rows = rows.map_err(|error| map_err(error.into()))?;
            fit_page(&rows, limit, budget, |page, continues| {
                let last = page.last().filter(|_| continues);
                let next_cursor = last.map(|last| {
                    let after = $position { $($key: last.$key.to_owned()),+ };
                    encode_cursor(&ListCursor { cutoff_ms, after })
                });
                to_value($result {
                    cutoff_ms,
                    $rows: page.to_vec(),
                    next_cursor: next_cursor.transpose()?,
                })
            })
        }
        .await
    };
}

#[derive(Serialize, Deserialize)]
struct ListCursor<P> {
    cutoff_ms: i64,
    after: P,
}

pub(super) async fn dispatch_observability(
    core: &DaemonCore,
    op: &str,
    params: Value,
) -> Result<Value, RpcError> {
    let error_budget = params
        .get("max_response_bytes")
        .and_then(Value::as_u64)
        .and_then(|bytes| response_budget(usize::try_from(bytes).ok()).ok())
        .unwrap_or(MAX_CONTROL_FRAME_BYTES);
    let result = match op {
        "observability.list_generations" => match parse_strict_params(params, op) {
            Ok(params) => list_generations(core, params).await,
            Err(error) => Err(error),
        },
        "observability.list_refine_attempts" => list_rows!(
            core,
            params,
            op,
            list_refine_attempts,
            ListRefineAttemptsResult { attempts },
            RefineAttemptPosition {
                started_at_ms,
                attempt_id
            }
        ),
        "observability.list_closure_reviews" => list_rows!(
            core,
            params,
            op,
            list_closure_reviews,
            ListClosureReviewsResult { reviews },
            ClosureReviewPosition {
                created_at_ms,
                review_id
            }
        ),
        "observability.list_closure_followups" => list_rows!(
            core,
            params,
            op,
            list_closure_followups,
            ListClosureFollowupsResult { followups },
            ClosureFollowupPosition {
                created_at_ms,
                repo,
                source_issue,
                followup_issue
            }
        ),
        "observability.lane_detail" => match parse_strict_params(params, op) {
            Ok(params) => lane_detail(core, params).await,
            Err(error) => Err(error),
        },
        _ => Err(unknown_op(op)),
    };
    result.map_err(|error| fit_error(op, error, error_budget))
}

/// Replaces the message of an error that does not fit the budget, and logs it instead.
fn fit_error(op: &str, error: RpcError, budget: usize) -> RpcError {
    let response = RpcResponse::err(Uuid::nil(), error.clone());
    if frame_len(&response).is_ok_and(|len| len <= budget) {
        return error;
    }
    warn!(op, code = %error.code, message = %error.message, "error does not fit the response budget");
    RpcError::new(error.code, "see foremand log")
}

async fn list_generations(core: &DaemonCore, p: ListGenerationsParams) -> Result<Value, RpcError> {
    let limit = page_limit(p.limit)?;
    let budget = response_budget(p.max_response_bytes)?;
    let repo = repo_key(p.repo)?;
    let (cutoff_ms, after) = list_start(core, p.cursor.as_deref())?;
    let filter = GenerationFilter {
        repo,
        issue: p.issue,
        pr: p.pr,
        attempt_id: p.attempt_id.map(|id| id.to_string()),
        role: p.role,
        since_ms: p.since_ms,
    };
    let rows = core
        .store
        .list_lane_generations(filter, cutoff_ms, after, limit + 1)
        .await
        .map_err(|error| map_err(error.into()))?;
    fit_page(&rows, limit, budget, |page, continues| {
        let next_cursor = match page.last().filter(|_| continues) {
            Some(last) => Some(encode_cursor(&ListCursor {
                cutoff_ms,
                after: GenerationPosition {
                    started_at_ms: last.started_at_ms,
                    attempt_id: last.attempt_id.clone(),
                    generation: last.generation,
                },
            })?),
            None => None,
        };
        to_value(ListGenerationsResult {
            cutoff_ms,
            generations: page.to_vec(),
            next_cursor,
        })
    })
}

fn page_limit(limit: Option<u32>) -> Result<usize, RpcError> {
    let limit = limit.unwrap_or(DEFAULT_PAGE);
    if !(1..=MAX_GENERATIONS_PAGE).contains(&limit) {
        return Err(invalid(format!("limit not in 1-{MAX_GENERATIONS_PAGE}")));
    }
    Ok(limit as usize)
}

fn repo_key(repo: Option<String>) -> Result<Option<String>, RpcError> {
    repo.map(|repo| RepoSlug::parse(&repo).map(|slug| slug.canonical_key()))
        .transpose()
        .map_err(|error| map_err(error.into()))
}

/// Returns the cutoff of the listing and the position after which its page starts.
fn list_start<P: DeserializeOwned>(
    core: &DaemonCore,
    cursor: Option<&str>,
) -> Result<(i64, Option<P>), RpcError> {
    Ok(match cursor.map(decode_cursor).transpose()? {
        Some(ListCursor { cutoff_ms, after }) => (cutoff_ms, Some(after)),
        None => (core.clock.now_utc().timestamp_millis(), None),
    })
}

async fn lane_detail(core: &DaemonCore, p: LaneDetailParams) -> Result<Value, RpcError> {
    let budget = response_budget(p.max_response_bytes)?;
    let after: Option<LaneDetailPosition> = p.cursor.as_deref().map(decode_cursor).transpose()?;
    let limit = MAX_GENERATIONS_PAGE as usize;
    let key = p.attempt_id.to_string();
    let (lane, items) = core
        .store
        .lane_detail(&key, after, limit + 1)
        .await
        .map_err(|error| map_err(error.into()))?
        .ok_or_else(|| RpcError::new(ERR_NOT_FOUND, "lane not found"))?;
    fit_page(&items, limit, budget, |page, continues| {
        let mut result = LaneDetailResult {
            lane: lane.clone(),
            generations: Vec::new(),
            findings: Vec::new(),
            notices: Vec::new(),
            next_cursor: match page.last().filter(|_| continues) {
                Some(last) => Some(encode_cursor(&last.position())?),
                None => None,
            },
        };
        for item in page {
            match item {
                LaneDetailItem::Generation(row) => result.generations.push(row.as_ref().clone()),
                LaneDetailItem::Finding(row) => result.findings.push(row.clone()),
                LaneDetailItem::Notice(row) => result.notices.push(row.clone()),
            }
        }
        to_value(result)
    })
}

fn response_budget(max_response_bytes: Option<usize>) -> Result<usize, RpcError> {
    let budget = max_response_bytes.unwrap_or(MAX_CONTROL_FRAME_BYTES);
    if budget < MIN_OBSERVABILITY_RESPONSE_BYTES {
        return Err(invalid(format!(
            "max_response_bytes must be at least {MIN_OBSERVABILITY_RESPONSE_BYTES}"
        )));
    }
    Ok(budget.min(MAX_CONTROL_FRAME_BYTES))
}

/// Builds the largest page of up to `limit` items whose serialized response fits the budget.
/// `build` receives the page and whether more items follow it.
fn fit_page<T>(
    items: &[T],
    limit: usize,
    budget: usize,
    build: impl Fn(&[T], bool) -> Result<Value, RpcError>,
) -> Result<Value, RpcError> {
    let page_of = |count: usize| {
        let page = build(&items[..count], count < items.len())?;
        let response = RpcResponse::ok(Uuid::nil(), page.clone());
        Ok((frame_len(&response)? <= budget).then_some(page))
    };
    let full = items.len().min(limit);
    if let Some(page) = page_of(full)? {
        return Ok(page);
    }
    let (mut fitting, mut too_large) = (0, full);
    let mut best = None;
    while too_large - fitting > 1 {
        let count = fitting.midpoint(too_large);
        match page_of(count)? {
            Some(page) => {
                best = Some(page);
                fitting = count;
            }
            None => too_large = count,
        }
    }
    best.ok_or_else(|| RpcError::new(ERR_PAGE_TOO_SMALL, "budget too small"))
}

fn frame_len(response: &RpcResponse) -> Result<usize, RpcError> {
    serde_json::to_vec(response)
        .map(|bytes| bytes.len())
        .map_err(|error| map_err(error.into()))
}

fn to_value(result: impl Serialize) -> Result<Value, RpcError> {
    to_rpc_json(result).map_err(map_err)
}

fn encode_cursor(cursor: &impl Serialize) -> Result<String, RpcError> {
    serde_json::to_vec(cursor)
        .map(|json| URL_SAFE_NO_PAD.encode(json))
        .map_err(|error| map_err(error.into()))
}

fn decode_cursor<T: DeserializeOwned>(cursor: &str) -> Result<T, RpcError> {
    URL_SAFE_NO_PAD
        .decode(cursor)
        .ok()
        .and_then(|json| serde_json::from_slice(&json).ok())
        .ok_or_else(|| invalid("invalid cursor"))
}

fn invalid(message: impl Into<String>) -> RpcError {
    RpcError::new(ERR_INVALID_PARAMS, message)
}
