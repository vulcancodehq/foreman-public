//! Response budgets and opaque cursors of paginated reads.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use super::{
    DEFAULT_SIDECAR_PAGE, ERR_PAGE_TOO_SMALL, MAX_SIDECAR_PAGE, MIN_OBSERVABILITY_RESPONSE_BYTES,
};
use crate::rpc::{RpcError, RpcResponse};
use crate::rpc_common::{ERR_INTERNAL, ERR_INVALID_PARAMS};

/// Upper bound of one serialized response, with its envelope and cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResponseBudget(usize);

impl ResponseBudget {
    /// Limits the caller's `max_response_bytes` to `server_max`.
    pub fn new(max_response_bytes: Option<usize>, server_max: usize) -> Result<Self, RpcError> {
        let bytes = max_response_bytes.unwrap_or(server_max);
        if bytes < MIN_OBSERVABILITY_RESPONSE_BYTES {
            return Err(RpcError::new(
                ERR_INVALID_PARAMS,
                format!("max_response_bytes must be at least {MIN_OBSERVABILITY_RESPONSE_BYTES}"),
            ));
        }
        Ok(Self(bytes.min(server_max)))
    }

    /// Reads the budget from `params` that may be invalid otherwise.
    pub fn of_request(params: &Value, server_max: usize) -> Self {
        params
            .get("max_response_bytes")
            .and_then(Value::as_u64)
            .and_then(|bytes| Self::new(usize::try_from(bytes).ok(), server_max).ok())
            .unwrap_or(Self(server_max))
    }

    pub const fn bytes(self) -> usize {
        self.0
    }

    fn fits(self, response: &RpcResponse) -> Result<bool, RpcError> {
        Ok(serde_json::to_vec(response).map_err(internal)?.len() <= self.0)
    }

    /// Returns the result that `build` makes from the most items, up to `available`, whose response
    /// fits. Fails with [`ERR_PAGE_TOO_SMALL`] when not even one item fits.
    pub fn fit<T: Serialize>(
        self,
        available: usize,
        build: impl Fn(usize) -> Result<T, RpcError>,
    ) -> Result<Value, RpcError> {
        let page_of = |count: usize| {
            let page = serde_json::to_value(build(count)?).map_err(internal)?;
            let response = RpcResponse::ok(Uuid::nil(), page.clone());
            Ok(self.fits(&response)?.then_some(page))
        };
        if let Some(page) = page_of(available)? {
            return Ok(page);
        }
        let (mut fitting, mut too_large) = (0, available);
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

    /// Shortens the message of an error whose response does not fit.
    pub fn fit_error(self, error: RpcError) -> RpcError {
        let response = RpcResponse::err(Uuid::nil(), error.clone());
        if matches!(self.fits(&response), Ok(true)) {
            return error;
        }
        RpcError::new(error.code, "message omitted")
    }
}

/// One validated request for a page of a newest-first listing. `P` is the position of a row.
#[derive(Debug, Clone)]
pub struct ListRequest<P> {
    /// Rows that are newer are left out of every page of the listing.
    pub cutoff_ms: i64,
    pub after: Option<P>,
    limit: usize,
    budget: ResponseBudget,
}

#[derive(Serialize, Deserialize)]
struct ListCursor<P> {
    cutoff_ms: i64,
    after: P,
}

impl<P: Serialize + DeserializeOwned> ListRequest<P> {
    /// Starts a listing at `now_ms`, or continues the one that `cursor` belongs to.
    pub fn new(
        (limit, cursor): (Option<u32>, Option<&str>),
        budget: ResponseBudget,
        now_ms: i64,
    ) -> Result<Self, RpcError> {
        let limit = limit.unwrap_or(DEFAULT_SIDECAR_PAGE);
        if !(1..=MAX_SIDECAR_PAGE).contains(&limit) {
            let message = format!("limit not in 1-{MAX_SIDECAR_PAGE}");
            return Err(RpcError::new(ERR_INVALID_PARAMS, message));
        }
        let (cutoff_ms, after) = match cursor.map(decode_cursor).transpose()? {
            Some(ListCursor { cutoff_ms, after }) => (cutoff_ms, Some(after)),
            None => (now_ms, None),
        };
        Ok(Self {
            cutoff_ms,
            after,
            limit: limit as usize,
            budget,
        })
    }

    /// How many rows to read. The one beyond the limit tells whether the listing continues.
    pub const fn rows_to_read(&self) -> usize {
        self.limit + 1
    }

    /// Builds the result from the most `rows` that fit, and the cursor behind them if more follow.
    pub fn page<T: Clone, R: Serialize>(
        &self,
        rows: &[T],
        position: impl Fn(&T) -> P,
        build: impl Fn(Vec<T>, Option<String>) -> R,
    ) -> Result<Value, RpcError> {
        self.budget.fit(rows.len().min(self.limit), |count| {
            let next_cursor = match rows[..count].last() {
                Some(last) if count < rows.len() => Some(encode_cursor(&ListCursor {
                    cutoff_ms: self.cutoff_ms,
                    after: position(last),
                })?),
                _ => None,
            };
            Ok(build(rows[..count].to_vec(), next_cursor))
        })
    }
}

fn internal(error: serde_json::Error) -> RpcError {
    RpcError::new(ERR_INTERNAL, error.to_string())
}

pub fn encode_cursor(cursor: &impl Serialize) -> Result<String, RpcError> {
    serde_json::to_vec(cursor)
        .map(|json| URL_SAFE_NO_PAD.encode(json))
        .map_err(internal)
}

pub fn decode_cursor<T: DeserializeOwned>(cursor: &str) -> Result<T, RpcError> {
    URL_SAFE_NO_PAD
        .decode(cursor)
        .ok()
        .and_then(|json| serde_json::from_slice(&json).ok())
        .ok_or_else(|| RpcError::new(ERR_INVALID_PARAMS, "invalid cursor"))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn response_len(result: &Value) -> usize {
        serde_json::to_vec(&RpcResponse::ok(Uuid::new_v4(), result.clone()))
            .unwrap()
            .len()
    }

    #[test]
    fn a_page_holds_the_most_items_whose_whole_response_fits() {
        let items: Vec<_> = (0..200).map(|n| format!("é\"{n:0>20}")).collect();
        let page = |count: usize| {
            let more = count < items.len();
            Ok(json!({"items": items[..count], "next": more.then(|| "c".repeat(90))}))
        };
        for bytes in [300, 512, 1024, 4096] {
            let budget = ResponseBudget::new(Some(bytes), 2048).unwrap();
            let result = budget.fit(items.len(), page).unwrap();
            let count = result["items"].as_array().unwrap().len();
            assert!(response_len(&result) <= bytes.min(2048), "{bytes}");
            assert!(count > 0 && response_len(&page(count + 1).unwrap()) > bytes.min(2048));
        }
        let smallest = ResponseBudget::new(Some(128), 2048).unwrap();
        let refused = smallest.fit(items.len(), page).unwrap_err();
        assert_eq!(refused.code, ERR_PAGE_TOO_SMALL);
        let frame = serde_json::to_vec(&RpcResponse::err(Uuid::new_v4(), refused)).unwrap();
        assert!(frame.len() <= 128, "{}", frame.len());
        let refused = ResponseBudget::new(Some(127), 2048).unwrap_err();
        assert_eq!(refused.code, ERR_INVALID_PARAMS);
    }

    #[test]
    fn every_error_fits_the_smallest_budget() {
        let params = json!({"max_response_bytes": 128, "unknown": 1});
        let budget = ResponseBudget::of_request(&params, 4096);
        for code in [ERR_INVALID_PARAMS, ERR_INTERNAL, "store_error", "not_found"] {
            let error = budget.fit_error(RpcError::new(code, "x".repeat(500)));
            assert_eq!(error.code, code);
            let frame = serde_json::to_vec(&RpcResponse::err(Uuid::new_v4(), error)).unwrap();
            assert!(frame.len() <= 128, "{code}: {}", frame.len());
        }
        for invalid in [json!({}), json!({"max_response_bytes": 3}), Value::Null] {
            let budget = ResponseBudget::of_request(&invalid, 4096);
            assert_eq!(budget.bytes(), 4096);
        }
    }
}
