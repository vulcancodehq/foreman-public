//! Reusable async Unix-domain socket JSON-RPC server with global and per-UID connection
//! caps, accept-error backoff, `payload_too_large` fallback, streaming support, and graceful drain.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use foreman_protocol::{
    FrameReader, MAX_CONTROL_FRAME_BYTES, ProtocolError, RpcError, RpcPayload, RpcRequest,
    RpcResponse, write_json_frame,
};
use nix::sys::socket::{MsgFlags, recv};
use serde_json::Value;
use tokio::io::Interest;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tokio::task::JoinSet;
use uuid::Uuid;

use crate::error::IpcError;
use crate::peer::{OsPeerAuthenticator, PeerAuthenticator, PeerCredentials};
use crate::privilege::{BoundUnixSocket, PreboundUnixSocket, bind_unix_socket};
use crate::sync_client::retry_eintr;

/// Canonical RPC error code sent when a handler's serialized response exceeds `max_response_frame_bytes`.
pub const ERR_PAYLOAD_TOO_LARGE: &str = "payload_too_large";

/// Boxed `Send` future alias for dyn-compatible [`RpcHandler`] dispatch.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Resource and timeout configuration for [`serve_unix_rpc`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnixRpcServerConfig {
    pub max_connections: usize,
    pub max_connections_per_uid: usize,
    pub max_request_frame_bytes: usize,
    pub max_response_frame_bytes: usize,
    pub read_timeout: Duration,
    pub write_timeout: Duration,
    pub shutdown_grace: Duration,
    pub accept_error_backoff: Duration,
}

impl Default for UnixRpcServerConfig {
    fn default() -> Self {
        Self {
            max_connections: 128,
            max_connections_per_uid: 64,
            max_request_frame_bytes: MAX_CONTROL_FRAME_BYTES,
            max_response_frame_bytes: MAX_CONTROL_FRAME_BYTES,
            read_timeout: Duration::from_secs(30),
            write_timeout: Duration::from_secs(30),
            shutdown_grace: Duration::from_secs(5),
            accept_error_backoff: Duration::from_millis(50),
        }
    }
}

impl UnixRpcServerConfig {
    /// Sets both `max_request_frame_bytes` and `max_response_frame_bytes` to `bytes`.
    pub const fn with_max_frame_bytes(mut self, bytes: usize) -> Self {
        self.max_request_frame_bytes = bytes;
        self.max_response_frame_bytes = bytes;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CancelTarget {
    JobId(String),
    RepoPr { repo: String, pr_number: u64 },
}

/// Shutdown watch of a server, with the trigger that [`RpcAction::RespondAndShutdown`] fires.
///
/// Built from a sender and its receiver, the trigger also stops every other holder of the watch.
/// Built from a receiver alone, it stops only the servers that share clones of this value.
#[derive(Debug, Clone)]
pub struct ServerShutdown {
    trigger: watch::Sender<bool>,
    requested: watch::Receiver<bool>,
}

impl ServerShutdown {
    pub fn trigger(&self) {
        self.trigger.send_replace(true);
    }

    async fn wait(mut self) {
        let mut triggered = self.trigger.subscribe();
        tokio::select! {
            _ = self.requested.wait_for(|requested| *requested) => {}
            _ = triggered.wait_for(|requested| *requested) => {}
        }
    }
}

impl From<watch::Receiver<bool>> for ServerShutdown {
    fn from(requested: watch::Receiver<bool>) -> Self {
        Self::from((watch::Sender::new(false), requested))
    }
}

impl From<(watch::Sender<bool>, watch::Receiver<bool>)> for ServerShutdown {
    fn from((trigger, requested): (watch::Sender<bool>, watch::Receiver<bool>)) -> Self {
        Self { trigger, requested }
    }
}

/// Owns the listener and its socket cleanup guard through active connection drain.
#[derive(Debug)]
pub struct UnixRpcDaemonServer {
    socket: BoundUnixSocket,
    config: UnixRpcServerConfig,
}

impl UnixRpcDaemonServer {
    pub fn new(socket: BoundUnixSocket, config: UnixRpcServerConfig) -> Self {
        Self { socket, config }
    }

    pub fn bind(
        path: &Path,
        mode: u32,
        create_parent_mode: Option<u32>,
        config: UnixRpcServerConfig,
    ) -> Result<Self, IpcError> {
        Ok(Self::new(
            bind_unix_socket(path, mode, None, create_parent_mode)?,
            config,
        ))
    }

    /// Starts listening on a pre-bound socket after any permanent privilege drop.
    pub fn from_prebound(
        socket: PreboundUnixSocket,
        backlog: i32,
        config: UnixRpcServerConfig,
    ) -> Result<Self, IpcError> {
        Ok(Self::new(socket.listen(backlog)?, config))
    }

    /// Serves with OS peer credentials. Stops accepting on a true or closed shutdown watch
    /// and drains in-flight requests up to the configured grace period.
    pub async fn serve(
        self,
        handler: Arc<dyn RpcHandler>,
        shutdown: impl Into<ServerShutdown>,
    ) -> Result<(), IpcError> {
        self.serve_with_authenticator(handler, Arc::new(OsPeerAuthenticator), shutdown)
            .await
    }

    pub async fn serve_with_authenticator(
        self,
        handler: Arc<dyn RpcHandler>,
        authenticator: Arc<dyn PeerAuthenticator>,
        shutdown: impl Into<ServerShutdown>,
    ) -> Result<(), IpcError> {
        self.serve_with_post_drain(handler, authenticator, shutdown, async {})
            .await
    }

    /// Runs service cleanup after connections drain and before releasing the socket lock.
    pub async fn serve_with_post_drain(
        self,
        handler: Arc<dyn RpcHandler>,
        authenticator: Arc<dyn PeerAuthenticator>,
        shutdown: impl Into<ServerShutdown>,
        post_drain: impl Future<Output = ()>,
    ) -> Result<(), IpcError> {
        let shutdown = shutdown.into();
        let (listener, _cleanup) = self.socket.into_tokio_listener()?;
        let server = ConnectionServer::new(
            self.config,
            handler,
            authenticator,
            shutdown.trigger.clone(),
        );
        let result = server.serve(listener, shutdown.wait()).await;
        post_drain.await;
        result
    }
}

/// Control action returned by [`RpcHandler::handle_request`].
#[derive(Debug)]
pub enum RpcAction {
    Respond(RpcResponse),
    /// Writes the response, then stops every server that shares the [`ServerShutdown`] trigger.
    RespondAndShutdown(RpcResponse),
    Streamed,
    Close,
}

impl RpcAction {
    /// Responds, and shuts down afterwards if `restart` was requested and the response accepts it.
    pub fn respond_to(restart: bool, response: RpcResponse) -> Self {
        if restart && matches!(response.payload, RpcPayload::Ok { .. }) {
            Self::RespondAndShutdown(response)
        } else {
            Self::Respond(response)
        }
    }
}

/// Framed connection handle passed to [`RpcHandler::handle_request`].
pub struct RpcConnection {
    peer: PeerCredentials,
    reader: OwnedReadHalf,
    writer: OwnedWriteHalf,
    max_response_frame_bytes: usize,
    write_timeout: Duration,
    shutdown: watch::Receiver<bool>,
    broken: bool,
}

impl RpcConnection {
    /// Returns the authenticated peer credentials for this connection.
    pub const fn peer(&self) -> PeerCredentials {
        self.peer
    }

    /// Returns the configured maximum response frame size in bytes.
    pub const fn max_response_frame_bytes(&self) -> usize {
        self.max_response_frame_bytes
    }

    /// Returns a watch receiver that transitions to `true` when server shutdown begins.
    pub fn shutdown_rx(&self) -> watch::Receiver<bool> {
        self.shutdown.clone()
    }

    /// Waits for peer EOF or a read error. When another request is already queued,
    /// leaves its bytes unread and waits for the caller to finish the current request.
    pub async fn wait_closed(&mut self) {
        let stream = self.reader.as_ref();
        wait_for_peer_close(stream, || {
            recv(stream.as_raw_fd(), &mut [0], MsgFlags::MSG_PEEK).map_err(io::Error::from)
        })
        .await;
    }

    async fn write_timed(&mut self, resp: &RpcResponse) -> Result<(), IpcError> {
        match tokio::time::timeout(
            self.write_timeout,
            write_json_frame(&mut self.writer, resp, self.max_response_frame_bytes),
        )
        .await
        {
            Ok(Ok(())) => Ok(()),
            Ok(Err(err)) => Err(err.into()),
            Err(_) => Err(IpcError::Timeout(self.write_timeout)),
        }
    }

    fn payload_too_large_frame(id: Uuid, len: usize, max: usize) -> RpcResponse {
        RpcResponse::err(
            id,
            RpcError::new(
                ERR_PAYLOAD_TOO_LARGE,
                format!("response payload size {len} exceeds maximum allowed {max} bytes"),
            ),
        )
    }

    /// Writes a unary response frame, substituting a bounded [`ERR_PAYLOAD_TOO_LARGE`] error frame
    /// if oversized while keeping the connection synchronized.
    pub async fn send_response(&mut self, resp: &RpcResponse) -> Result<(), IpcError> {
        if self.broken {
            return Err(IpcError::Poisoned);
        }
        match self.write_timed(resp).await {
            Ok(()) => Ok(()),
            Err(IpcError::Protocol(ProtocolError::FrameTooLarge { len, max })) => {
                let fallback = Self::payload_too_large_frame(resp.id, len, max);
                self.write_timed(&fallback)
                    .await
                    .inspect_err(|_| self.broken = true)
            }
            Err(err) => {
                self.broken = true;
                Err(err)
            }
        }
    }

    async fn send_stream_frame(&mut self, resp: &RpcResponse) -> Result<(), IpcError> {
        if self.broken {
            return Err(IpcError::Poisoned);
        }
        match self.write_timed(resp).await {
            Ok(()) => Ok(()),
            Err(IpcError::Protocol(ProtocolError::FrameTooLarge { len, max })) => {
                let fallback = Self::payload_too_large_frame(resp.id, len, max);
                let _ = self.write_timed(&fallback).await;
                self.broken = true;
                Err(ProtocolError::FrameTooLarge { len, max }.into())
            }
            Err(err) => {
                self.broken = true;
                Err(err)
            }
        }
    }

    /// Sends a non-terminal streaming chunk frame (`stream: true, done: false`).
    ///
    /// If the chunk exceeds `max_response_frame_bytes`, writes a terminal [`ERR_PAYLOAD_TOO_LARGE`]
    /// error frame, marks the connection closed/poisoned so no further stream frames can be sent,
    /// and returns `Err(IpcError::Protocol(ProtocolError::FrameTooLarge { .. }))`.
    pub async fn send_chunk(&mut self, id: Uuid, result: Value) -> Result<(), IpcError> {
        self.send_stream_frame(&RpcResponse::stream_chunk(id, result))
            .await
    }

    /// Sends the terminal streaming frame (`stream: true, done: true`).
    pub async fn send_done(&mut self, id: Uuid, result: Value) -> Result<(), IpcError> {
        self.send_stream_frame(&RpcResponse::stream_done(id, result))
            .await
    }
}

async fn wait_for_peer_close(stream: &UnixStream, mut peek: impl FnMut() -> io::Result<usize>) {
    let peeked = stream
        .async_io(Interest::READABLE, || retry_eintr(&mut peek))
        .await;
    if matches!(peeked, Ok(n) if n > 0) {
        std::future::pending::<()>().await;
    }
}

/// Async handler trait implemented by Foreman Unix RPC daemons.
pub trait RpcHandler: Send + Sync + 'static {
    /// Fail-closed peer authorization checked immediately after `accept()` before reading any frame.
    fn authorize_peer(&self, _peer: PeerCredentials) -> Result<(), RpcError> {
        Ok(())
    }

    /// Optional per-peer connection cap override (defaults to `config.max_connections_per_uid`).
    fn max_connections_for_peer(&self, _peer: PeerCredentials, default_max: usize) -> usize {
        default_max
    }

    /// Reports an admitted connection with the peer UID's live connection count, itself included.
    fn on_connection_admitted(&self, _peer: PeerCredentials, _active: usize) {}

    /// Reports a connection refused at the per-UID cap.
    fn on_connection_rejected(&self, _peer: PeerCredentials, _cap: usize) {}

    /// Invoked once when the server stops accepting new connections and begins draining.
    fn on_shutdown(&self) {}

    /// Dispatches a validated v1 [`RpcRequest`].
    fn handle_request<'a>(
        &'a self,
        peer: PeerCredentials,
        req: RpcRequest,
        conn: &'a mut RpcConnection,
    ) -> BoxFuture<'a, RpcAction>;
}

struct PerUidLimiter(Mutex<HashMap<u32, usize>>);

impl PerUidLimiter {
    fn try_acquire(self: &Arc<Self>, uid: u32, cap: usize) -> Option<(PerUidPermit, usize)> {
        let mut map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let count = map.entry(uid).or_insert(0);
        if *count >= cap.max(1) {
            return None;
        }
        *count += 1;
        let permit = PerUidPermit {
            uid,
            limiter: Arc::clone(self),
        };
        Some((permit, *count))
    }
}

struct PerUidPermit {
    uid: u32,
    limiter: Arc<PerUidLimiter>,
}

impl Drop for PerUidPermit {
    fn drop(&mut self) {
        let mut map = self.limiter.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = map.get_mut(&self.uid) {
            *count -= 1;
            if *count == 0 {
                map.remove(&self.uid);
            }
        }
    }
}

// Rust drops fields in declaration order. Release permits before the fd closes.
struct GuardedConn<T> {
    _uid: Option<PerUidPermit>,
    _global: OwnedSemaphorePermit,
    inner: T,
}

impl<T> GuardedConn<T> {
    fn map<U>(self, f: impl FnOnce(T) -> U) -> GuardedConn<U> {
        let Self {
            _uid,
            _global,
            inner,
        } = self;
        GuardedConn {
            _uid,
            _global,
            inner: f(inner),
        }
    }
}

fn is_transient_accept_error(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::Interrupted
            | io::ErrorKind::WouldBlock
    ) || matches!(
        err.raw_os_error(),
        Some(libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM)
    )
}

/// Serves framed v1 JSON-RPC over `listener` using OS kernel peer credentials until `shutdown` completes.
pub async fn serve_unix_rpc(
    listener: UnixListener,
    config: UnixRpcServerConfig,
    handler: Arc<dyn RpcHandler>,
    shutdown: impl Future<Output = ()>,
) -> Result<(), IpcError> {
    serve_unix_rpc_with_authenticator(
        listener,
        config,
        handler,
        Arc::new(OsPeerAuthenticator),
        shutdown,
    )
    .await
}

/// Variant of [`serve_unix_rpc`] accepting a custom [`PeerAuthenticator`].
pub async fn serve_unix_rpc_with_authenticator(
    listener: UnixListener,
    config: UnixRpcServerConfig,
    handler: Arc<dyn RpcHandler>,
    authenticator: Arc<dyn PeerAuthenticator>,
    shutdown: impl Future<Output = ()>,
) -> Result<(), IpcError> {
    let trigger = watch::Sender::new(false);
    let mut triggered = trigger.subscribe();
    ConnectionServer::new(config, handler, authenticator, trigger)
        .serve(listener, async move {
            tokio::select! {
                () = shutdown => {}
                _ = triggered.wait_for(|requested| *requested) => {}
            }
        })
        .await
}

async fn accept_connections(
    listener: &UnixListener,
    server: &Arc<ConnectionServer>,
    mut shutdown: Pin<&mut impl Future<Output = ()>>,
    shutdown_rx: &watch::Receiver<bool>,
    tasks: &mut JoinSet<()>,
) -> io::Result<()> {
    loop {
        while tasks.try_join_next().is_some() {}
        let accepted = tokio::select! {
            biased;
            () = &mut shutdown => return Ok(()),
            accepted = listener.accept() => accepted,
        };
        match accepted {
            Ok((stream, _)) => server.spawn(stream, shutdown_rx, tasks),
            Err(err) => {
                log_accept_error(err)?;
                tokio::select! {
                    biased;
                    () = &mut shutdown => return Ok(()),
                    () = tokio::time::sleep(server.config.accept_error_backoff) => {}
                }
            }
        }
    }
}

fn log_accept_error(err: io::Error) -> io::Result<()> {
    if is_transient_accept_error(&err) {
        tracing::warn!(error = %err, "transient Unix RPC accept error; backing off");
        return Ok(());
    }
    tracing::error!(error = %err, "fatal Unix RPC accept error; shutting down");
    Err(err)
}

struct ConnectionServer {
    config: UnixRpcServerConfig,
    handler: Arc<dyn RpcHandler>,
    authenticator: Arc<dyn PeerAuthenticator>,
    global_sem: Arc<Semaphore>,
    uid_limiter: Arc<PerUidLimiter>,
    trigger: watch::Sender<bool>,
}

impl ConnectionServer {
    fn new(
        config: UnixRpcServerConfig,
        handler: Arc<dyn RpcHandler>,
        authenticator: Arc<dyn PeerAuthenticator>,
        trigger: watch::Sender<bool>,
    ) -> Arc<Self> {
        Arc::new(Self {
            config,
            handler,
            authenticator,
            global_sem: Arc::new(Semaphore::new(config.max_connections.max(1))),
            uid_limiter: Arc::new(PerUidLimiter(Mutex::new(HashMap::new()))),
            trigger,
        })
    }

    async fn serve(
        self: Arc<Self>,
        listener: UnixListener,
        shutdown: impl Future<Output = ()>,
    ) -> Result<(), IpcError> {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let mut tasks = JoinSet::new();
        tokio::pin!(shutdown);
        let result = accept_connections(
            &listener,
            &self,
            shutdown.as_mut(),
            &shutdown_rx,
            &mut tasks,
        )
        .await;

        let _ = shutdown_tx.send(true);
        self.handler.on_shutdown();
        drop(listener);
        if !tasks.is_empty() {
            let drain = async { while tasks.join_next().await.is_some() {} };
            if tokio::time::timeout(self.config.shutdown_grace, drain)
                .await
                .is_err()
            {
                tasks.abort_all();
                while tasks.join_next().await.is_some() {}
            }
        }
        result.map_err(IpcError::Io)
    }

    fn spawn(
        self: &Arc<Self>,
        stream: UnixStream,
        shutdown: &watch::Receiver<bool>,
        tasks: &mut JoinSet<()>,
    ) {
        let Some(peer) = self.authenticate(&stream) else {
            return;
        };
        let Ok(permit) = Arc::clone(&self.global_sem).try_acquire_owned() else {
            tracing::warn!(
                max_connections = self.config.max_connections,
                "Unix RPC global limit reached"
            );
            return;
        };
        let guarded = GuardedConn {
            _uid: None,
            _global: permit,
            inner: stream,
        };
        let server = Arc::clone(self);
        let shutdown = shutdown.clone();
        tasks.spawn(async move { server.handle_connection(peer, guarded, shutdown).await });
    }

    fn authenticate(&self, stream: &UnixStream) -> Option<PeerCredentials> {
        let Ok(peer) = self.authenticator.authenticate(stream) else {
            tracing::warn!("failed to read Unix peer credentials; dropping connection");
            return None;
        };
        if let Err(err) = self.handler.authorize_peer(peer) {
            tracing::warn!(uid = peer.uid, gid = peer.gid, pid = ?peer.pid, code = %err.code, "rejected unauthorized peer");
            return None;
        }
        Some(peer)
    }

    async fn handle_connection(
        &self,
        peer: PeerCredentials,
        mut guarded: GuardedConn<UnixStream>,
        mut shutdown: watch::Receiver<bool>,
    ) {
        let config = self.config;
        let cap = self
            .handler
            .max_connections_for_peer(peer, config.max_connections_per_uid);
        let Some((uid_permit, active)) = self.uid_limiter.try_acquire(peer.uid, cap) else {
            tracing::warn!(
                uid = peer.uid,
                cap,
                "per-UID Unix RPC connection limit reached"
            );
            self.handler.on_connection_rejected(peer, cap);
            return;
        };
        guarded._uid = Some(uid_permit);
        self.handler.on_connection_admitted(peer, active);
        let mut guarded = guarded.map(|stream| {
            let (reader, writer) = stream.into_split();
            RpcConnection {
                peer,
                reader,
                writer,
                max_response_frame_bytes: config.max_response_frame_bytes,
                write_timeout: config.write_timeout,
                shutdown: shutdown.clone(),
                broken: false,
            }
        });

        let conn = &mut guarded.inner;
        let mut frame_reader = FrameReader::new();
        while let Some(req) = read_request(conn, &mut frame_reader, config, &mut shutdown).await {
            let action = match req.validate() {
                Ok(_) => self.handler.handle_request(peer, req, conn).await,
                Err(err) => RpcAction::Respond(RpcResponse::err(req.id, err)),
            };
            if !self.finish(conn, action).await {
                break;
            }
        }
    }

    /// Completes `action` and returns whether the connection stays open.
    async fn finish(&self, conn: &mut RpcConnection, action: RpcAction) -> bool {
        match action {
            RpcAction::Respond(resp) => conn.send_response(&resp).await.is_ok(),
            RpcAction::RespondAndShutdown(resp) => {
                let _ = conn.send_response(&resp).await;
                self.trigger.send_replace(true);
                false
            }
            RpcAction::Streamed => !conn.broken,
            RpcAction::Close => false,
        }
    }
}

fn log_idle_expiry(uid: u32, timeout: Duration) {
    tracing::debug!(uid, ?timeout, "idle Unix RPC connection expired");
}

async fn read_request(
    conn: &mut RpcConnection,
    frame_reader: &mut FrameReader,
    config: UnixRpcServerConfig,
    shutdown: &mut watch::Receiver<bool>,
) -> Option<RpcRequest> {
    let read = tokio::time::timeout(
        config.read_timeout,
        frame_reader.read_json_frame(&mut conn.reader, config.max_request_frame_bytes),
    );
    let result = tokio::select! {
        biased;
        _ = shutdown.wait_for(|done| *done) => return None,
        result = read => result,
    };
    let Ok(result) = result else {
        if frame_reader.has_partial_frame() {
            tracing::warn!(uid = conn.peer.uid, timeout = ?config.read_timeout, "Unix RPC read timed out");
        } else {
            log_idle_expiry(conn.peer.uid, config.read_timeout);
        }
        return None;
    };
    result
        .inspect_err(
            |err| tracing::warn!(uid = conn.peer.uid, error = %err, "Unix RPC frame read error"),
        )
        .ok()
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::sync::Notify;

    #[derive(Default)]
    struct Restartable {
        entered: Notify,
        release: Notify,
        shutdowns: AtomicUsize,
    }

    impl RpcHandler for Restartable {
        fn on_shutdown(&self) {
            self.shutdowns.fetch_add(1, Ordering::SeqCst);
        }

        fn handle_request<'a>(
            &'a self,
            _peer: PeerCredentials,
            req: RpcRequest,
            _conn: &'a mut RpcConnection,
        ) -> BoxFuture<'a, RpcAction> {
            Box::pin(async move {
                let response = match req.op() {
                    Some("refused") => RpcResponse::err(req.id, RpcError::new("forbidden", "no")),
                    _ => RpcResponse::ok(req.id, Value::Null),
                };
                if req.op() == Some("slow") {
                    self.entered.notify_one();
                    self.release.notified().await;
                }
                RpcAction::respond_to(req.op() != Some("slow"), response)
            })
        }
    }

    async fn send(stream: &mut UnixStream, op: &str) {
        let request = RpcRequest::new(op, Value::Null);
        write_json_frame(stream, &request, MAX_CONTROL_FRAME_BYTES)
            .await
            .unwrap();
    }

    async fn receive(stream: &mut UnixStream) -> Option<RpcResponse> {
        FrameReader::new()
            .read_json_frame(stream, MAX_CONTROL_FRAME_BYTES)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn an_accepted_restart_is_acknowledged_then_drains_every_server_on_the_trigger() {
        let dir = tempfile::tempdir().unwrap();
        let paths = ["restarted.sock", "sibling.sock"].map(|name| dir.path().join(name));
        let handler = Arc::new(Restartable::default());
        let (trigger, mut requested) = watch::channel(false);
        let servers = paths.each_ref().map(|path| {
            let server =
                UnixRpcDaemonServer::bind(path, 0o600, None, UnixRpcServerConfig::default());
            let shutdown = (trigger.clone(), requested.clone());
            tokio::spawn(server.unwrap().serve(handler.clone(), shutdown))
        });

        let mut slow = UnixStream::connect(&paths[1]).await.unwrap();
        send(&mut slow, "slow").await;
        handler.entered.notified().await;
        let mut idle = UnixStream::connect(&paths[1]).await.unwrap();
        let mut refused = UnixStream::connect(&paths[0]).await.unwrap();
        send(&mut refused, "refused").await;
        assert!(!receive(&mut refused).await.unwrap().is_ok());
        assert!(!*requested.borrow());

        let mut caller = UnixStream::connect(&paths[0]).await.unwrap();
        send(&mut caller, "restart").await;
        assert!(receive(&mut caller).await.unwrap().is_ok());
        assert!(receive(&mut caller).await.is_none());
        requested.wait_for(|requested| *requested).await.unwrap();
        assert!(receive(&mut idle).await.is_none());

        handler.release.notify_one();
        assert!(receive(&mut slow).await.unwrap().is_ok());
        for server in servers {
            server.await.unwrap().unwrap();
        }
        assert_eq!(handler.shutdowns.load(Ordering::SeqCst), 2);
        assert!(paths.iter().all(|path| !path.exists()));
    }

    #[tokio::test]
    async fn a_restart_stops_a_server_without_a_shared_trigger_even_if_its_caller_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.sock");
        let server = UnixRpcDaemonServer::bind(&path, 0o600, None, UnixRpcServerConfig::default());
        let (_stop, requested) = watch::channel(false);
        let handler = Arc::new(Restartable::default());
        let server = tokio::spawn(server.unwrap().serve(handler, requested));
        let mut caller = UnixStream::connect(&path).await.unwrap();
        send(&mut caller, "restart").await;
        drop(caller);
        server.await.unwrap().unwrap();
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn daemon_keeps_the_socket_locked_during_post_drain_cleanup() {
        struct Idle;

        impl RpcHandler for Idle {
            fn handle_request<'a>(
                &'a self,
                _peer: PeerCredentials,
                _req: RpcRequest,
                _conn: &'a mut RpcConnection,
            ) -> BoxFuture<'a, RpcAction> {
                Box::pin(async { RpcAction::Close })
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.sock");
        let bind = || UnixRpcDaemonServer::bind(&path, 0o600, None, UnixRpcServerConfig::default());
        let server = bind().unwrap();
        let (_stop, shutdown) = watch::channel(true);
        server
            .serve_with_post_drain(
                Arc::new(Idle),
                Arc::new(OsPeerAuthenticator),
                shutdown,
                async {
                    assert!(matches!(bind(), Err(IpcError::SocketInUse { .. })));
                },
            )
            .await
            .unwrap();
        assert!(bind().is_ok());
    }

    #[tokio::test]
    async fn waiting_for_peer_close_retries_an_interrupted_peek() {
        let (stream, peer) = UnixStream::pair().unwrap();
        drop(peer);
        let mut outcomes = [Err(io::ErrorKind::Interrupted.into()), Ok(0)].into_iter();
        wait_for_peer_close(&stream, || outcomes.next().unwrap()).await;
        assert!(outcomes.next().is_none());
    }

    #[test]
    fn guarded_conn_drops_permits_before_inner_direct_and_mapped() {
        struct Probe(Arc<Semaphore>, Arc<PerUidLimiter>, Arc<AtomicBool>);
        impl Drop for Probe {
            fn drop(&mut self) {
                let ok = self.0.available_permits() == 1 && self.1.try_acquire(7, 1).is_some();
                self.2.store(ok, Ordering::SeqCst);
            }
        }
        let sem = Arc::new(Semaphore::new(1));
        let lim = Arc::new(PerUidLimiter(Mutex::new(HashMap::new())));
        for (with_uid, mapped) in [(false, false), (true, false), (true, true)] {
            let freed = Arc::new(AtomicBool::new(false));
            let _uid = with_uid.then(|| lim.try_acquire(7, 1).unwrap().0);
            let _global = Arc::clone(&sem).try_acquire_owned().unwrap();
            let g = GuardedConn {
                _uid,
                _global,
                inner: Probe(Arc::clone(&sem), Arc::clone(&lim), Arc::clone(&freed)),
            };
            if mapped {
                drop(g.map(|p| (p, 1u8)));
            } else {
                drop(g);
            }
            assert!(freed.load(Ordering::SeqCst), "uid={with_uid} map={mapped}");
        }
    }
}
