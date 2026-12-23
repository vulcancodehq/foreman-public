//! Descriptor-pinned directories, Unix sockets, and privilege dropping.

mod acl;
mod cred_drop;
mod dir_tree;
mod fs_trust;
pub mod rundir;
mod socket_bind;

pub use acl::has_extended_acl;
pub use cred_drop::{PrivilegeDropOutcome, TargetUser, drop_privileges_permanently};
pub use dir_tree::{
    ensure_owned_dir_traversable, ensure_private_dir_tree, ensure_private_leaf_dir_tree,
    ensure_traversable_dir_tree, verify_trusted_ancestors,
};
pub use fs_trust::{
    ensure_private_dir, ensure_trusted_runtime_dir, is_trusted_ancestor_meta,
    is_trusted_macos_system_group_dir, open_dir_nofollow, open_trusted_dir_chain,
};
pub use socket_bind::{
    BoundUnixSocket, MAX_SUN_PATH_BYTES, PreboundUnixSocket, SocketCleanupGuard, bind_unix_socket,
    bind_unix_socket_unlistening, validate_sun_path,
};

pub(crate) use fs_trust::{
    ConfigDirAccess, ConfinedDirChain, open_trusted_dir_chain_confined, open_user_config_dir,
};
pub(crate) use socket_bind::unix_stream_socket;

use std::io;
use std::path::Path;

use nix::errno::Errno;

use crate::error::IpcError;

fn unsafe_path(path: &Path, reason: &'static str) -> IpcError {
    IpcError::UnsafePath {
        path: path.to_path_buf(),
        reason,
    }
}

fn io_path(path: &Path, source: impl Into<io::Error>) -> IpcError {
    IpcError::IoPath {
        path: path.to_path_buf(),
        source: source.into(),
    }
}

fn syscall(op: &'static str) -> impl FnOnce(Errno) -> IpcError {
    move |source| IpcError::Syscall { op, source }
}
