//! Local control socket. Only the account of the daemon may use it.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use foreman_ipc::{
    BoxFuture, PeerCredentials, RpcAction, RpcConnection, RpcHandler, UnixRpcDaemonServer,
    UnixRpcPool, UnixRpcPoolConfig, UnixRpcServerConfig, current_euid,
};
use foreman_protocol::{
    ERR_FORBIDDEN, ERR_INTERNAL, ERR_INVALID_PARAMS, ERR_UNKNOWN_OP, RpcError, RpcRequest,
    RpcResponse, parse_empty_params, parse_strict_or_empty,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::engine::{Engine, Mode};
use crate::error::{CoordError, CoordResult};

const CLIENT_TIMEOUT: Duration = Duration::from_secs(900);

#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::IntoStaticStr, strum::VariantArray)]
#[strum(prefix = "coordinator.", serialize_all = "snake_case")]
pub enum ControlOp {
    Status,
    Drain,
    Undrain,
    EmergencyStop,
    Inspect,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InspectParams {
    /// Limits the report to one issue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<u64>,
}

impl ControlOp {
    fn parse(op: &str) -> Option<Self> {
        <Self as strum::VariantArray>::VARIANTS
            .iter()
            .copied()
            .find(|known| <&str>::from(known) == op)
    }
}

struct ControlHandler {
    engine: Arc<Engine>,
}

fn internal(error: impl ToString) -> RpcError {
    RpcError::new(ERR_INTERNAL, error.to_string())
}

impl ControlHandler {
    async fn dispatch(&self, op: &str, params: Value) -> Result<Value, RpcError> {
        let known = ControlOp::parse(op)
            .ok_or_else(|| RpcError::new(ERR_UNKNOWN_OP, "unknown coordinator operation"))?;
        let inspected = if known == ControlOp::Inspect {
            if !(params.is_null() || params.is_object()) {
                let reason = format!("{op} takes an object of parameters");
                return Err(RpcError::new(ERR_INVALID_PARAMS, reason));
            }
            parse_strict_or_empty::<InspectParams>(params, op)?
        } else {
            parse_empty_params(params, op)?;
            InspectParams::default()
        };
        let engine = Arc::clone(&self.engine);
        match known {
            ControlOp::Status => engine
                .health()
                .await
                .map(|health| json!(health))
                .map_err(internal),
            ControlOp::Inspect => engine.inspect(inspected.issue).await.map_err(internal),
            ControlOp::Drain | ControlOp::Undrain => {
                let mode = engine
                    .set_draining(known == ControlOp::Drain)
                    .await
                    .map_err(internal)?;
                Ok(json!({
                    "draining": mode == Mode::Draining,
                    "emergency_stopped": mode == Mode::Stopped,
                }))
            }
            ControlOp::EmergencyStop => tokio::spawn(async move { engine.emergency_stop().await })
                .await
                .map(|report| json!(report))
                .map_err(internal),
        }
    }
}

impl RpcHandler for ControlHandler {
    fn authorize_peer(&self, peer: PeerCredentials) -> Result<(), RpcError> {
        if peer.uid == current_euid() {
            Ok(())
        } else {
            Err(RpcError::new(ERR_FORBIDDEN, "only the founder may connect"))
        }
    }

    fn handle_request<'a>(
        &'a self,
        _peer: PeerCredentials,
        mut request: RpcRequest,
        _conn: &'a mut RpcConnection,
    ) -> BoxFuture<'a, RpcAction> {
        Box::pin(async move {
            let params = request.params.take();
            let op = request.op().unwrap_or_default();
            let response = match self.dispatch(op, params).await {
                Ok(result) => RpcResponse::ok(request.id, result),
                Err(error) => RpcResponse::err(request.id, error),
            };
            RpcAction::Respond(response)
        })
    }
}

pub fn bind(socket: &Path) -> CoordResult<UnixRpcDaemonServer> {
    let config = UnixRpcServerConfig::default();
    Ok(UnixRpcDaemonServer::bind(socket, 0o600, None, config)?)
}

pub async fn serve(
    server: UnixRpcDaemonServer,
    engine: Arc<Engine>,
    shutdown: watch::Receiver<bool>,
) -> CoordResult<()> {
    server
        .serve(Arc::new(ControlHandler { engine }), shutdown)
        .await?;
    Ok(())
}

pub async fn call(socket: &Path, op: ControlOp) -> CoordResult<Value> {
    call_with_params(socket, op, Value::Null).await
}

pub async fn call_with_params(socket: &Path, op: ControlOp, params: Value) -> CoordResult<Value> {
    let config = UnixRpcPoolConfig {
        timeout: CLIENT_TIMEOUT,
        expected_peer_uid: Some(current_euid()),
        ..UnixRpcPoolConfig::default()
    };
    let pool = UnixRpcPool::new(socket.to_path_buf(), config);
    Ok(pool.call((&op).into(), params).await?)
}

/// Whether nothing listens on the control socket, so no daemon can act on a request.
pub fn is_offline(error: &CoordError) -> bool {
    matches!(error, CoordError::Ipc(error) if matches!(**error, foreman_ipc::IpcError::Connect { .. }))
}
