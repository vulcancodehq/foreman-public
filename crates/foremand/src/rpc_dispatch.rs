use foreman_protocol::RpcError;
use serde::Serialize;
use serde_json::Value;

use crate::error::{ForemandError, ForemandResult};

pub(crate) fn to_json_value<T: Serialize>(result: ForemandResult<T>) -> Result<Value, RpcError> {
    result
        .and_then(|value| serde_json::to_value(value).map_err(ForemandError::SerdeJson))
        .map_err(|error| error.to_rpc_error())
}

macro_rules! call {
    ($op:expr, $params:expr, $handler:ident($($arg:expr),+)) => {
        $crate::rpc_dispatch::call!(@parse foreman_protocol::parse_strict_params, $op, $params, $handler($($arg),+))
    };
    (opt $op:expr, $params:expr, $handler:ident($($arg:expr),+)) => {
        $crate::rpc_dispatch::call!(@parse foreman_protocol::parse_strict_or_empty, $op, $params, $handler($($arg),+))
    };
    (@parse $parse:path, $op:expr, $params:expr, $handler:ident($($arg:expr),+)) => {
        Some(match $parse($params, $op) {
            Ok(params) => $crate::rpc_dispatch::to_json_value($handler($($arg,)+ params).await),
            Err(error) => Err(error),
        })
    };
}

pub(crate) use call;
