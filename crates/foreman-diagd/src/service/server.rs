use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use foreman_ipc::transcript::spawn_periodic;
use foreman_ipc::{
    BoundUnixSocket, BoxFuture, IpcError, PeerCredentials, RpcAction, RpcConnection, RpcHandler,
    ServerShutdown, UnixRpcDaemonServer, UnixRpcServerConfig,
};
use foreman_protocol::{MAX_ARTIFACT_FRAME_BYTES, MAX_CONTROL_FRAME_BYTES, RpcError, RpcRequest};
use tokio::sync::watch;

use super::{DiagService, RESTART_OP, err};
use crate::peer::{PeerAuthenticator, is_peer_role_allowed};
use crate::rpc::ERR_FORBIDDEN;

const PRUNE_INTERVAL: Duration = Duration::from_secs(60);

const RPC_CONFIG: UnixRpcServerConfig = UnixRpcServerConfig {
    max_connections: 64,
    max_connections_per_uid: 32,
    max_request_frame_bytes: MAX_CONTROL_FRAME_BYTES,
    max_response_frame_bytes: MAX_ARTIFACT_FRAME_BYTES,
    read_timeout: Duration::from_secs(30),
    write_timeout: Duration::from_secs(15),
    shutdown_grace: Duration::from_secs(10),
    accept_error_backoff: Duration::from_millis(50),
};

impl RpcHandler for DiagService {
    fn authorize_peer(&self, peer: PeerCredentials) -> Result<(), RpcError> {
        let role = self.config().uid_map.resolve(peer.uid);
        if is_peer_role_allowed(role) {
            Ok(())
        } else {
            tracing::warn!(uid = peer.uid, role = ?role, "diagd refused unauthorized peer");
            Err(err(ERR_FORBIDDEN, "caller not authorized"))
        }
    }

    fn on_shutdown(&self) {
        self.begin_shutdown();
    }

    fn handle_request<'a>(
        &'a self,
        peer: PeerCredentials,
        req: RpcRequest,
        conn: &'a mut RpcConnection,
    ) -> BoxFuture<'a, RpcAction> {
        let restart = req.op() == Some(RESTART_OP);
        Box::pin(async move {
            let response = self
                .handle_connected_request(peer, req, conn.wait_closed())
                .await;
            RpcAction::respond_to(restart, response)
        })
    }
}

pub struct DiagServer {
    server: UnixRpcDaemonServer,
    service: Arc<DiagService>,
    auth: Arc<dyn PeerAuthenticator>,
}

impl DiagServer {
    pub fn bind(
        path: impl Into<PathBuf>,
        service: Arc<DiagService>,
        auth: Arc<dyn PeerAuthenticator>,
        mode: u32,
    ) -> Result<Self, IpcError> {
        let server =
            UnixRpcDaemonServer::bind(&path.into(), mode, Some(0o755), rpc_config(&service))?;
        Ok(Self {
            server,
            service,
            auth,
        })
    }

    pub fn from_bound(
        bound: BoundUnixSocket,
        service: Arc<DiagService>,
        auth: Arc<dyn PeerAuthenticator>,
    ) -> Result<Self, IpcError> {
        Ok(Self {
            server: UnixRpcDaemonServer::new(bound, rpc_config(&service)),
            service,
            auth,
        })
    }

    /// Sweeps orphaned state while holding the socket's exclusive bind lock.
    pub async fn sweep_orphaned_dirs(&self) -> (usize, usize) {
        self.service.sweep_orphaned_dirs().await
    }

    pub async fn serve(self, shutdown: impl Into<ServerShutdown>) -> Result<(), IpcError> {
        let (stop_pruning, stopped) = watch::channel(false);
        let workspaces = Arc::clone(self.service.workspaces());
        let pruning = spawn_periodic(PRUNE_INTERVAL, stopped, move || {
            let workspaces = Arc::clone(&workspaces);
            async move { workspaces.prune_base_trees().await }
        });
        let handler: Arc<dyn RpcHandler> = self.service.clone();
        let result = self
            .server
            .serve_with_authenticator(handler, self.auth, shutdown)
            .await;
        stop_pruning.send_replace(true);
        pruning.abort();
        let _ = pruning.await;
        self.service.shutdown().await;
        result
    }
}

fn rpc_config(service: &DiagService) -> UnixRpcServerConfig {
    let grace = Duration::from_secs(service.config().cleanup_grace_secs);
    UnixRpcServerConfig {
        shutdown_grace: super::replay::cleanup_budget(grace)
            .saturating_add(grace.saturating_mul(3))
            .saturating_add(RPC_CONFIG.shutdown_grace),
        ..RPC_CONFIG
    }
}
