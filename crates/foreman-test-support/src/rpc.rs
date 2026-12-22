//! Unix-socket JSON-framed RPC client helpers and fault-injection mock server.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use foreman_protocol::{
    FrameReader, MAX_CONTROL_FRAME_BYTES, RpcError, RpcPayload, RpcRequest, RpcResponse,
    write_json_frame,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::{UnixListener, UnixStream};
use tokio::runtime::Runtime;
use tokio::sync::watch;
use tokio::task::{JoinHandle, JoinSet};

use crate::{fixture, peer::SwitchPeerAuth};

/// Sends one control-frame RPC request to `sock` and asserts matching request/response IDs.
pub async fn rpc_call(sock: &Path, op: &str, params: Value) -> RpcResponse {
    rpc_call_with_limit(sock, op, params, MAX_CONTROL_FRAME_BYTES).await
}

/// Sends one RPC request with an explicit maximum frame size limit.
pub async fn rpc_call_with_limit(
    sock: &Path,
    op: &str,
    params: Value,
    max_frame_bytes: usize,
) -> RpcResponse {
    let mut stream = fixture(UnixStream::connect(sock).await, "connect rpc sock");
    let mut reader = FrameReader::new();
    rpc_call_on(&mut stream, &mut reader, op, params, max_frame_bytes).await
}

/// Sends one RPC request over an existing connection and checks the response ID.
pub async fn rpc_call_on(
    stream: &mut UnixStream,
    reader: &mut FrameReader,
    op: &str,
    params: Value,
    max_frame_bytes: usize,
) -> RpcResponse {
    let req = RpcRequest::new(op, params);
    let id = req.id;
    fixture(
        write_json_frame(stream, &req, max_frame_bytes).await,
        "write rpc request",
    );
    let response = fixture(
        reader.read_json_frame(stream, max_frame_bytes).await,
        "read rpc response",
    );
    let resp: RpcResponse = fixture(response.ok_or("connection closed before response"), op);
    assert_eq!(resp.id, id, "mismatched rpc response id for op {op}");
    resp
}

/// Sends an RPC request and asserts an `Ok` payload, returning the raw JSON value.
pub async fn rpc_ok(sock: &Path, op: &str, params: Value) -> Value {
    let result = match rpc_call(sock, op, params).await.payload {
        RpcPayload::Ok { result } => Ok(result),
        other => Err(format!("{op}: {other:?}")),
    };
    fixture(result, "expected successful RPC response")
}

/// Sends an RPC request, asserts `Ok`, and deserializes the result into `T`.
pub async fn rpc_ok_typed<T: DeserializeOwned>(sock: &Path, op: &str, params: Value) -> T {
    let val = rpc_ok(sock, op, params).await;
    fixture(serde_json::from_value(val), "deserialize rpc ok payload")
}

/// Sends an RPC request and asserts an `Err` payload, returning the [`RpcError`].
pub async fn rpc_err(sock: &Path, op: &str, params: Value) -> RpcError {
    let result = match rpc_call(sock, op, params).await.payload {
        RpcPayload::Err { error } => Ok(error),
        other => Err(format!("{op}: {other:?}")),
    };
    fixture(result, "expected RPC error response")
}

/// Switches `auth` to `uid` and invokes [`rpc_call`].
pub async fn rpc_call_as(
    auth: &SwitchPeerAuth,
    uid: u32,
    sock: &Path,
    op: &str,
    params: Value,
) -> RpcResponse {
    auth.set_uid(uid);
    rpc_call(sock, op, params).await
}

/// Connects to `sock`, sends a probe request, and asserts the server hard-drops the connection
/// without returning any RPC response frame.
pub async fn assert_dropped(sock: &Path) {
    assert_dropped_with(sock, "ping", json!({})).await;
}

/// Switches `auth` to `uid`, sends `(op, params)` to `sock`, and asserts the peer hard-drops
/// or refuses the connection before sending any RPC response.
pub async fn expect_connection_refused_as(
    auth: &SwitchPeerAuth,
    uid: u32,
    sock: &Path,
    op: &str,
    params: Value,
) {
    auth.set_uid(uid);
    assert_dropped_with(sock, op, params).await;
}

async fn assert_dropped_with(sock: &Path, op: &str, params: Value) {
    let mut stream = fixture(UnixStream::connect(sock).await, "connect before drop check");
    let req = RpcRequest::new(op, params);
    if write_json_frame(&mut stream, &req, MAX_CONTROL_FRAME_BYTES)
        .await
        .is_err()
    {
        return;
    }
    let res: Result<Option<RpcResponse>, _> = FrameReader::new()
        .read_json_frame(&mut stream, MAX_CONTROL_FRAME_BYTES)
        .await;
    assert!(
        !matches!(res, Ok(Some(_))),
        "expected hard-drop for op {op}, got {res:?}"
    );
}

/// In-process Unix-socket mock RPC server for fault-injection and CLI wire tests.
///
/// Owns a small background Tokio runtime so synchronous CLI integration tests can spawn it
/// directly without repeating runtime/accept-loop boilerplate. `_tmp` is declared last so the
/// runtime shuts down cleanly before the socket directory is removed.
pub struct MockUnixRpcServer {
    pub socket_path: PathBuf,
    pub captured: Arc<Mutex<Vec<(String, Value)>>>,
    shutdown_tx: watch::Sender<bool>,
    task: Option<JoinHandle<()>>,
    rt: Runtime,
    _tmp: Option<TempDir>,
}

impl MockUnixRpcServer {
    pub fn start<F>(socket_name: &str, handler: F) -> Self
    where
        F: Fn(&str, &Value) -> Result<Value, RpcError> + Send + Sync + 'static,
    {
        let tmp = fixture(TempDir::new(), "create mock RPC tempdir");
        let socket_path = tmp.path().join(socket_name);
        Self::start_inner(socket_path, Some(tmp), handler)
    }

    /// Starts a mock Unix-socket RPC server bound at an explicit caller-owned `socket_path`.
    pub fn start_at<F>(socket_path: impl Into<PathBuf>, handler: F) -> Self
    where
        F: Fn(&str, &Value) -> Result<Value, RpcError> + Send + Sync + 'static,
    {
        Self::start_inner(socket_path.into(), None, handler)
    }

    fn start_inner<F>(socket_path: PathBuf, tmp: Option<TempDir>, handler: F) -> Self
    where
        F: Fn(&str, &Value) -> Result<Value, RpcError> + Send + Sync + 'static,
    {
        let captured = Arc::new(Mutex::new(Vec::new()));
        let (cap_srv, handler) = (Arc::clone(&captured), Arc::new(handler));
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let rt = fixture(
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build(),
            "build mock rpc runtime",
        );
        let listener = fixture(
            rt.block_on(async { UnixListener::bind(&socket_path) }),
            "bind sock",
        );
        let task = rt.spawn(async move {
            let mut conns = JoinSet::new();
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => if *shutdown_rx.borrow() { break; },
                    Some(_) = conns.join_next(), if !conns.is_empty() => {}
                    res = listener.accept() => {
                        let Ok((mut stream, _)) = res else { break };
                        let (cap, h) = (Arc::clone(&cap_srv), Arc::clone(&handler));
                        conns.spawn(async move {
                            let mut reader = FrameReader::new();
                            while let Ok(Some(req)) = reader
                                .read_json_frame::<RpcRequest, _>(&mut stream, MAX_CONTROL_FRAME_BYTES)
                                .await
                            {
                                let Ok(op) = req.validate() else { break };
                                {
                                    let Ok(mut captured) = cap.lock() else { break };
                                    captured.push((op.to_owned(), req.params.clone()));
                                }
                                let resp = match h(op, &req.params) {
                                    Ok(v) => RpcResponse::ok(req.id, v),
                                    Err(e) => RpcResponse::err(req.id, e),
                                };
                                if write_json_frame(&mut stream, &resp, MAX_CONTROL_FRAME_BYTES)
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                        });
                    }
                }
            }
            conns.abort_all();
            while conns.join_next().await.is_some() {}
        });
        Self {
            socket_path,
            captured,
            shutdown_tx,
            task: Some(task),
            rt,
            _tmp: tmp,
        }
    }
}

impl Drop for MockUnixRpcServer {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(task) = self.task.take() {
            let _ = self.rt.block_on(task);
        }
    }
}
