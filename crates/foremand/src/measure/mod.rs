use crate::core::DaemonCore;
use crate::rpc_dispatch::call;
use foreman_protocol::RpcError;
use serde_json::Value;
use std::sync::Arc;

mod authority;
mod claim;
mod confirmation;
mod confirmation_history;
mod decision;
mod github;
mod import;
mod inputs;
pub use foreman_contract::performance::workload_digest;
pub(crate) use inputs::{declaration_identity, spec_digest};
mod observation;
mod private_store;
mod publish;
mod refresh;
mod target;
mod ticket;
mod ticket_state;
mod verification;
mod verification_body;

pub use claim::handle_measure_claim;
pub use import::handle_measure_import;
pub use refresh::handle_measure_refresh;
pub use ticket::handle_measure_ticket;
pub use verification::handle_measure_open_verification;

/// Dispatches founder-only `measure.*` RPC ops, returning `None` for non-measure ops.
pub(crate) async fn dispatch_measure_unary(
    core: &Arc<DaemonCore>,
    op: &str,
    params: Value,
) -> Option<Result<Value, RpcError>> {
    match op {
        "measure.ticket" => call!(op, params, handle_measure_ticket(core)),
        "measure.claim" => call!(op, params, handle_measure_claim(core)),
        "measure.import" => call!(op, params, handle_measure_import(core)),
        "measure.open_verification" => {
            call!(op, params, handle_measure_open_verification(core))
        }
        "measure.refresh" => call!(op, params, handle_measure_refresh(core)),
        _ => None,
    }
}
