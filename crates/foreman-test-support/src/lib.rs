//! Shared Tier-0 test harnesses for Foreman workspace `[dev-dependencies]`.
//!
//! Zero-cycle leaf dev crate: depends only on `foreman-protocol`, `foreman-ipc`, and
//! already-locked workspace crates. Never added to any production `[dependencies]`.

pub mod capability;
pub mod clocks;
pub mod git;
pub mod peer;
pub mod png;
pub mod proc;
pub mod rpc;
pub mod rsa;

pub use capability::{FakeCapabilityBroker, lane_claims};
pub use clocks::{AtomicClock, FixedClock, ManualClock};
pub use git::{TestGitRepo, git};
pub use peer::{
    SwitchPeerAuth, UID_BROKER, UID_DIAGNOSTIC, UID_FOUNDER, UID_LANE_PRIMARY, UID_LANE_ROUTED,
    UID_QA, UID_RELAY, UID_REVIEWER, UID_UNKNOWN, test_uid_role_map,
};
pub use png::{encode_rgba_png, fill_rect_rgba, make_png, make_seeded_png, solid_rgba};
pub use proc::{
    ChildGuard, FifoRendezvous, HANG_GUARD, create_fifo, wait_for_condition, wait_until_async,
};
pub use rpc::{
    MockUnixRpcServer, assert_dropped, expect_connection_refused_as, rpc_call, rpc_call_as,
    rpc_call_on, rpc_call_with_limit, rpc_err, rpc_ok, rpc_ok_typed,
};
pub use rsa::{TestRsaKeypair, test_rsa_keypair};

#[track_caller]
fn fixture<T, E: std::fmt::Debug>(result: Result<T, E>, operation: &str) -> T {
    assert!(result.is_ok(), "{operation}: {:?}", result.as_ref().err());
    let Ok(value) = result else {
        unreachable!();
    };
    value
}
