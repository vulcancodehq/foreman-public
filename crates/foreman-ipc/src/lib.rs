//! Shared Unix-domain socket IPC primitives for Foreman daemons and CLIs.
//!
//! Default features are strictly synchronous and zero-Tokio (no `tokio` or `tracing`
//! direct or transitive dependencies, and no direct `zeroize` dependency). Enable
//! `async-server` for the async pooled client (`pool`) and Unix RPC server (`server`).

pub mod cli;
pub mod cmd;
pub mod config;
pub mod daemon;
pub mod error;
pub mod peer;
pub mod privilege;
pub mod sync_client;
pub mod transcript;

#[cfg(feature = "async-server")]
pub mod broker_client;
#[cfg(feature = "async-server")]
pub mod capability_verifier;
#[cfg(feature = "async-server")]
pub mod pool;
#[cfg(feature = "async-server")]
pub mod server;
#[cfg(feature = "async-server")]
pub mod verified_pulls;

#[cfg(feature = "async-server")]
pub use broker_client::BrokerRpcClient;
#[cfg(feature = "async-server")]
pub use capability_verifier::{
    CapabilityBroker, CapabilitySyncState, CapabilityVerifier, RevocationCheck, RevocationPolicy,
    lane_account_for_role,
};
pub use config::{
    DEFAULT_MAX_CONFIG_BYTES, TrustedFileError, TrustedFileMode, TrustedFilePolicy,
    default_foreman_state_dir, default_foreman_state_dir_from, map_trusted_file_error,
    non_empty_abs_dir, non_empty_os_path, normalize_lexical, normalize_socket_path,
    open_subdir_nofollow, read_dir_names_at, read_regular_file_at_nofollow,
    read_regular_file_bounded, read_regular_file_bounded_nofollow, read_trusted_bytes,
    read_trusted_bytes_into, read_trusted_json, resolve_foreman_state_dir_from, validate_model_id,
};
#[cfg(feature = "async-server")]
pub use config::{HttpUrlError, parse_http_url, read_trusted_json_zeroized};
pub use daemon::{
    DEFAULT_LAUNCHD_PATH, DEFAULT_LOG_DIR, LaunchdProcessType, LaunchdSession, LaunchdSpec,
    PrebindOutcome, SIDECAR_THROTTLE_SECS, effective_home_dir, parse_octal_mode,
    prebind_and_drop_privileges, render_launchd_plist, set_private_umask, xml_escape,
};
#[cfg(feature = "async-server")]
pub use daemon::{
    DaemonCommonArgs, build_multi_thread_runtime, init_daemon_tracing, shutdown_signal_channel,
    shutdown_signal_pair, wait_for_shutdown_signal,
};
pub use error::IpcError;
#[cfg(feature = "async-server")]
pub use peer::{
    Clock, OsPeerAuthenticator, PeerAuthenticator, SystemClock, peer_credentials, verify_peer_uid,
};
pub use peer::{
    PeerCredentials, PeerMapError, UidRoleMap, build_uid_role_map, current_egid, current_euid,
    current_gid, current_uid, peer_credentials_std, resolve_user_uid, resolve_username_uid,
    verify_peer_uid_std,
};
#[cfg(feature = "async-server")]
pub use pool::{RetryPolicy, UnixRpcPool, UnixRpcPoolConfig};
pub use privilege::{
    BoundUnixSocket, MAX_SUN_PATH_BYTES, PreboundUnixSocket, PrivilegeDropOutcome,
    SocketCleanupGuard, TargetUser, bind_unix_socket, bind_unix_socket_unlistening,
    drop_privileges_permanently, ensure_owned_dir_traversable, ensure_private_dir,
    ensure_private_dir_tree, ensure_private_leaf_dir_tree, ensure_traversable_dir_tree,
    ensure_trusted_runtime_dir, is_trusted_ancestor_meta, is_trusted_macos_system_group_dir,
    open_dir_nofollow, open_trusted_dir_chain, validate_sun_path, verify_trusted_ancestors,
};
#[cfg(feature = "async-server")]
pub use server::{
    BoxFuture, CancelTarget, ERR_PAYLOAD_TOO_LARGE, RpcAction, RpcConnection, RpcHandler,
    ServerShutdown, UnixRpcDaemonServer, UnixRpcServerConfig, serve_unix_rpc,
    serve_unix_rpc_with_authenticator,
};
pub use sync_client::{
    SyncRpcConfig, SyncUnixRpcClient, read_frame_sync, read_json_frame_sync, write_frame_sync,
    write_json_frame_sync,
};
#[cfg(feature = "async-server")]
pub use verified_pulls::{VerifiedPull, VerifiedPulls};

#[cfg(test)]
pub(crate) mod test_spawn_guard {
    use std::sync::{PoisonError, RwLock, RwLockReadGuard};

    // A spawned child holds a copy of every open descriptor until it execs, and macOS lacks
    // SOCK_CLOEXEC, so a copy taken between socket() and FD_CLOEXEC survives the exec. Either copy
    // keeps a listener accepting connections after the test drops it.
    static LOCK: RwLock<()> = RwLock::new(());

    /// Excludes child spawns from before a test creates a listener until it has observed that
    /// the dropped listener refuses connections.
    pub(crate) fn listener_lifetime() -> RwLockReadGuard<'static, ()> {
        LOCK.read().unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn command_status(
        command: &mut std::process::Command,
    ) -> std::io::Result<std::process::ExitStatus> {
        let mut child = {
            let _guard = LOCK.write().unwrap_or_else(PoisonError::into_inner);
            command.spawn()?
        };
        child.wait()
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn command_output(
        command: &mut std::process::Command,
    ) -> std::io::Result<std::process::Output> {
        let child = {
            let _guard = LOCK.write().unwrap_or_else(PoisonError::into_inner);
            command
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()?
        };
        child.wait_with_output()
    }
}
