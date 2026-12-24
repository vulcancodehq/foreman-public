//! Founder-only (`foremand.sock`, `0600`) and dedicated capability-authenticated lane
//! (`foremand-lane.sock`, `0666`) Unix domain socket JSON-RPC servers backed by `foreman_ipc`.

mod events;
mod founder;
mod lane;
mod observability;
mod slots;

pub use founder::RpcServer;
pub use lane::LaneRpcServer;

use std::io;
use std::time::Duration;

use foreman_ipc::{IpcError, RpcAction, UnixRpcServerConfig};
use foreman_protocol::{
    ERR_UNKNOWN_OP, MAX_CONTROL_FRAME_BYTES, RpcError, RpcResponse, parse_strict_or_empty,
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use tokio::sync::{broadcast, broadcast::error::RecvError, watch};
use uuid::Uuid;

use crate::error::{ForemandError, ForemandResult};

fn ipc_server_config(cfg: &crate::config::DaemonConfig) -> UnixRpcServerConfig {
    let cap = cfg.max_rpc_connections.max(1);
    UnixRpcServerConfig {
        max_connections: cap,
        max_connections_per_uid: cap,
        max_request_frame_bytes: MAX_CONTROL_FRAME_BYTES,
        max_response_frame_bytes: MAX_CONTROL_FRAME_BYTES,
        read_timeout: cfg.rpc_read_timeout,
        write_timeout: cfg.rpc_write_timeout,
        shutdown_grace: cfg.default_stop_grace,
        accept_error_backoff: Duration::from_millis(50),
    }
}

fn lane_ipc_server_config(cfg: &crate::config::DaemonConfig) -> UnixRpcServerConfig {
    let mut out = ipc_server_config(cfg);
    out.max_connections_per_uid = (out.max_connections / 2).max(1);
    out
}

async fn wait_for_shutdown(mut shutdown: watch::Receiver<bool>) {
    if *shutdown.borrow_and_update() {
        return;
    }
    while shutdown.changed().await.is_ok() {
        if *shutdown.borrow() {
            return;
        }
    }
}

fn map_serve_result(res: Result<(), IpcError>) -> io::Result<()> {
    match res {
        Ok(()) => Ok(()),
        Err(IpcError::Io(e)) => Err(e),
        Err(IpcError::IoPath { source, .. }) => Err(source),
        Err(other) => Err(io::Error::other(other.to_string())),
    }
}

fn parse<T: DeserializeOwned>(params: Value) -> Result<T, RpcError> {
    parse_strict_or_empty(params, "control")
}

fn map_err(err: ForemandError) -> RpcError {
    err.to_rpc_error()
}

fn to_rpc_json<T: Serialize>(value: T) -> ForemandResult<Value> {
    serde_json::to_value(value).map_err(ForemandError::SerdeJson)
}

fn respond(id: Uuid, result: Result<Value, RpcError>) -> RpcAction {
    RpcAction::Respond(match result {
        Ok(value) => RpcResponse::ok(id, value),
        Err(err) => RpcResponse::err(id, err),
    })
}

fn unknown_op(op: &str) -> RpcError {
    RpcError::new(ERR_UNKNOWN_OP, format!("unknown op: {op}"))
}

async fn recv_revocation(rx: &mut Option<broadcast::Receiver<Uuid>>) -> Result<Uuid, RecvError> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_serialization_failure_returns_internal_error() {
        struct Unserializable;

        impl Serialize for Unserializable {
            fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
                Err(serde::ser::Error::custom("injected serialization failure"))
            }
        }

        let err = to_rpc_json(Unserializable).map_err(map_err).unwrap_err();
        assert_eq!(err.code, foreman_protocol::ERR_INTERNAL);
    }

    #[test]
    fn founder_and_lane_ipc_configs_set_expected_per_uid_limits() {
        let mut cfg = crate::config::DaemonConfig::default();
        for (configured, expected_founder, expected_lane) in [(64, 64, 32), (4, 4, 2), (1, 1, 1)] {
            cfg.max_rpc_connections = configured;
            let founder = ipc_server_config(&cfg);
            let lane = lane_ipc_server_config(&cfg);
            assert_eq!(
                (founder.max_connections, founder.max_connections_per_uid),
                (expected_founder, expected_founder)
            );
            assert_eq!(
                (lane.max_connections, lane.max_connections_per_uid),
                (expected_founder, expected_lane)
            );
        }
    }
}
