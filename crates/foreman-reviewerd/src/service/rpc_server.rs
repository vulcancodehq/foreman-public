use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use super::ReviewerService;
use crate::peer::{OsPeerAuthenticator, PeerAuthenticator, is_peer_role_allowed};
use crate::rpc::{ERR_FORBIDDEN, ReviewerOp};
use foreman_ipc::{
    BoundUnixSocket, BoxFuture as IpcBoxFuture, IpcError, PeerCredentials, RpcAction,
    RpcConnection, RpcHandler, ServerShutdown, UnixRpcDaemonServer, UnixRpcServerConfig,
    bind_unix_socket,
};
use foreman_protocol::{MAX_CONTROL_FRAME_BYTES, RpcError, RpcRequest};

pub const DEFAULT_REVIEWER_MAX_CONNECTIONS: usize = 64;
pub const DEFAULT_REVIEWER_MAX_CONNECTIONS_PER_UID: usize = 32;
pub const DEFAULT_REVIEWER_MAX_FRAME_BYTES: usize = 1024 * 1024;
pub const DEFAULT_REVIEWER_FRAME_READ_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_REVIEWER_FRAME_WRITE_TIMEOUT: Duration = Duration::from_secs(15);

pub(super) const RESULT_ENVELOPE_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReviewerServerLimits {
    pub max_connections: usize,
    pub max_connections_per_uid: usize,
    pub max_frame_bytes: usize,
    pub frame_read_timeout: Duration,
    pub frame_write_timeout: Duration,
}

impl Default for ReviewerServerLimits {
    fn default() -> Self {
        Self {
            max_connections: DEFAULT_REVIEWER_MAX_CONNECTIONS,
            max_connections_per_uid: DEFAULT_REVIEWER_MAX_CONNECTIONS_PER_UID,
            max_frame_bytes: DEFAULT_REVIEWER_MAX_FRAME_BYTES,
            frame_read_timeout: DEFAULT_REVIEWER_FRAME_READ_TIMEOUT,
            frame_write_timeout: DEFAULT_REVIEWER_FRAME_WRITE_TIMEOUT,
        }
    }
}

impl ReviewerServerLimits {
    pub(super) fn frame_bytes(self) -> usize {
        self.max_frame_bytes.min(MAX_CONTROL_FRAME_BYTES)
    }

    pub(super) fn result_bytes(self) -> usize {
        self.frame_bytes().saturating_sub(RESULT_ENVELOPE_BYTES)
    }
}

struct ReviewerRpcHandler {
    service: Arc<ReviewerService>,
}

impl RpcHandler for ReviewerRpcHandler {
    fn authorize_peer(&self, peer: PeerCredentials) -> Result<(), RpcError> {
        let role = self.service.config().uid_map.resolve(peer.uid);
        if is_peer_role_allowed(role) {
            Ok(())
        } else {
            tracing::warn!(uid = peer.uid, role = ?role, "reviewerd refused unauthorized peer");
            Err(RpcError::new(
                ERR_FORBIDDEN,
                "caller not authorized for foreman-reviewerd",
            ))
        }
    }

    fn on_shutdown(&self) {
        self.service.begin_shutdown();
    }

    fn handle_request<'a>(
        &'a self,
        peer: PeerCredentials,
        req: RpcRequest,
        conn: &'a mut RpcConnection,
    ) -> IpcBoxFuture<'a, RpcAction> {
        let role = self.service.config().uid_map.resolve(peer.uid);
        let mut shutdown = conn.shutdown_rx();
        let restart = req.op() == Some(ReviewerOp::Restart.as_str());
        Box::pin(async move {
            let fut = self.service.handle_request(role, req);
            if restart {
                return RpcAction::respond_to(restart, fut.await);
            }
            tokio::pin!(fut);
            loop {
                tokio::select! {
                    biased;
                    changed = shutdown.changed() => {
                        if changed.is_err() || *shutdown.borrow() {
                            return RpcAction::Close;
                        }
                    }
                    resp = &mut fut => return RpcAction::Respond(resp),
                }
            }
        })
    }
}

pub struct ReviewerServer {
    server: UnixRpcDaemonServer,
    service: Arc<ReviewerService>,
    authenticator: Arc<dyn PeerAuthenticator>,
}

impl ReviewerServer {
    pub fn bind(
        socket_path: impl Into<PathBuf>,
        service: Arc<ReviewerService>,
        authenticator: Arc<dyn PeerAuthenticator>,
        socket_mode: u32,
    ) -> Result<Self, IpcError> {
        let socket_path = socket_path.into();
        let bound = bind_unix_socket(&socket_path, socket_mode, None, Some(0o755))?;
        Self::from_bound(bound, service, authenticator)
    }

    pub fn bind_os(
        socket_path: impl Into<PathBuf>,
        service: Arc<ReviewerService>,
        socket_mode: u32,
    ) -> Result<Self, IpcError> {
        Self::bind(
            socket_path,
            service,
            Arc::new(OsPeerAuthenticator),
            socket_mode,
        )
    }

    pub fn from_bound(
        bound: BoundUnixSocket,
        service: Arc<ReviewerService>,
        authenticator: Arc<dyn PeerAuthenticator>,
    ) -> Result<Self, IpcError> {
        let limits = service.limits();
        Ok(Self {
            server: UnixRpcDaemonServer::new(bound, limits.into()),
            service,
            authenticator,
        })
    }

    pub fn from_bound_os(
        bound: BoundUnixSocket,
        service: Arc<ReviewerService>,
    ) -> Result<Self, IpcError> {
        Self::from_bound(bound, service, Arc::new(OsPeerAuthenticator))
    }

    pub fn service(&self) -> &Arc<ReviewerService> {
        &self.service
    }

    pub async fn serve(self, shutdown: impl Into<ServerShutdown>) -> Result<(), IpcError> {
        let service = self.service;
        self.server
            .serve_with_post_drain(
                Arc::new(ReviewerRpcHandler {
                    service: Arc::clone(&service),
                }),
                self.authenticator,
                shutdown,
                service.shutdown_active_jobs(),
            )
            .await
    }
}

impl From<ReviewerServerLimits> for UnixRpcServerConfig {
    fn from(limits: ReviewerServerLimits) -> Self {
        let max_frame = limits.frame_bytes();
        Self {
            max_connections: limits.max_connections,
            max_connections_per_uid: limits.max_connections_per_uid,
            max_request_frame_bytes: max_frame,
            max_response_frame_bytes: max_frame,
            read_timeout: limits.frame_read_timeout,
            write_timeout: limits.frame_write_timeout,
            shutdown_grace: Duration::from_secs(5),
            accept_error_backoff: Duration::from_millis(50),
        }
    }
}
