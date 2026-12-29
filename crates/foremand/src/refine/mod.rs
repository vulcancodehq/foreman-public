use crate::core::DaemonCore;
use crate::rpc_dispatch::call;
use foreman_contract::refine::{choices, coverage, draft, evidence};
use foreman_protocol::RpcError;
use serde_json::Value;
use std::sync::Arc;

pub(crate) use foreman_contract::refine::visual::{
    visual_acceptance_matcher, visual_recipes_for_paths,
};
pub(crate) use lane::{render_yaml_scalar_quoted, section_bytes, update_current_spec_hash};
pub(crate) use visual::{ALLOWLIST_PATH, recipe_directories, unpaired_companions};
mod apply;
mod body_merge;
mod brief;
mod brief_context;
mod edit;
mod lane;
mod live_checks;
mod next;
mod refresh;
mod snapshot;
mod visual;

pub use apply::handle_refine_apply;
pub use brief::handle_refine_brief;
pub use next::handle_refine_next;
pub use refresh::handle_refine_refresh;

/// Dispatches founder-only `refine.*` RPC ops, returning `None` for non-refine ops.
pub(crate) async fn dispatch_refine_unary(
    core: &Arc<DaemonCore>,
    op: &str,
    params: Value,
) -> Option<Result<Value, RpcError>> {
    match op {
        "refine.next" => call!(op, params, handle_refine_next(core)),
        "refine.brief" => call!(op, params, handle_refine_brief(core)),
        "refine.apply" => call!(op, params, handle_refine_apply(core)),
        "refine.refresh" => call!(op, params, handle_refine_refresh(core)),
        _ => None,
    }
}
