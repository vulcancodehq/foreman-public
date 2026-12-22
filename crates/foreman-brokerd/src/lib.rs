//! `foreman-brokerd`: Foreman v2 credential & capability broker daemon.
//!
//! Holds GitHub App private keys, reviewer credentials, and the ephemeral per-boot 256-bit
//! capability secret in `mlock`-hardened, zeroize-on-drop memory. Authenticates every Unix
//! domain socket peer via kernel credentials (`getpeereid` / `SO_PEERCRED`) and enforces a
//! fail-closed role-to-operation authorization matrix.

pub mod capability;
pub mod config;
pub mod peer;
pub mod policy;
pub mod secrets;
pub mod server;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
pub mod traits;
