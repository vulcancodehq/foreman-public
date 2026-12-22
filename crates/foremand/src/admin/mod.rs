//! Administrative RPCs are available only on the founder control socket.

mod alerts;
mod approvals;
mod authority;
mod capacity;
mod findings;
mod lint;
mod notices;

use foreman_git::RepoSlug;
use foreman_protocol::RpcError;
use serde_json::Value;

use crate::core::DaemonCore;
use crate::error::ForemandResult;
use crate::rpc_dispatch::call;

pub use alerts::{
    handle_alert_check, handle_alert_delivered, handle_alert_list, handle_alert_record,
};
pub use approvals::{
    ApprovalLifecycleOp, handle_founder_approval_list, handle_founder_approval_op,
    handle_founder_approval_request,
};
pub use authority::{
    handle_authority_check, handle_authority_grant, handle_authority_readiness,
    handle_authority_revoke, handle_authority_role_clear, handle_authority_role_set,
    handle_authority_show, handle_authority_update,
};
pub use capacity::{handle_capacity_clear, handle_capacity_status};
pub use findings::{handle_finding_add, handle_finding_list};
pub use lint::handle_lint;
pub use notices::{
    handle_founder_notice_ack, handle_founder_notice_list, handle_founder_notice_record,
};

type DispatchResult = Option<Result<Value, RpcError>>;

/// Dispatches founder-only admin/governance RPC ops, returning `None` for non-admin ops.
pub(crate) async fn dispatch_admin_unary(
    core: &DaemonCore,
    op: &str,
    params: Value,
) -> Option<Result<Value, RpcError>> {
    match op.split_once('.') {
        Some(("authority", _)) => authority::dispatch(core, op, params).await,
        Some(("alert", _)) => alerts::dispatch(core, op, params).await,
        Some(("founder_notice" | "notice", _)) => notices::dispatch(core, op, params).await,
        Some(("founder_approval", _)) => approvals::dispatch(core, op, params).await,
        Some(("capacity", _)) => capacity::dispatch(core, op, params).await,
        Some(("finding", _)) => findings::dispatch(core, op, params).await,
        None if op == "lint" => call!(op, params, handle_lint(core)),
        _ => None,
    }
}

fn normalize_repo_slug(repo: &str) -> ForemandResult<String> {
    Ok(RepoSlug::parse(repo)?.canonical().as_str().to_owned())
}
