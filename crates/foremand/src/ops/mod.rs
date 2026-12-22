mod activity;
mod handover;
mod project_sync;
mod repo_init;
mod repo_query;

use foreman_contract::schema::is_valid_calendar_date;
use foreman_git::RepoSlug;
use foreman_protocol::RpcError;
use foreman_store::RepoRecord;
use serde_json::Value;

use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};
use crate::rpc_dispatch::call;

use self::activity::handle_activity_report;
use self::handover::{handle_handover_generate, handle_recovery_prompt_generate};
use self::project_sync::handle_project_sync;
use self::repo_init::handle_repo_init;
use self::repo_query::{handle_repo_config, handle_repo_lanes, handle_repo_state};

/// Dispatches founder-only repository and reporting RPCs. Unhandled methods return `None`.
pub(crate) async fn dispatch_parity_unary(
    core: &DaemonCore,
    op: &str,
    params: Value,
) -> Option<Result<Value, RpcError>> {
    match op {
        "activity.report" => call!(opt op, params, handle_activity_report(core)),
        "handover.generate" => call!(op, params, handle_handover_generate(core)),
        "recovery_prompt.generate" => call!(op, params, handle_recovery_prompt_generate(core)),
        "project.sync" => call!(op, params, handle_project_sync(core)),
        _ => dispatch_repo_unary(core, op, params).await,
    }
}

async fn dispatch_repo_unary(
    core: &DaemonCore,
    op: &str,
    params: Value,
) -> Option<Result<Value, RpcError>> {
    match op {
        "repo.state" => call!(op, params, handle_repo_state(core)),
        "repo.lanes" => call!(op, params, handle_repo_lanes(core)),
        "repo.config" => call!(op, params, handle_repo_config(core)),
        "repo.init" => call!(op, params, handle_repo_init(core)),
        _ => None,
    }
}

fn normalize_repo(raw: &str) -> ForemandResult<RepoSlug> {
    Ok(RepoSlug::parse(raw)?.canonical())
}

fn validate_today(today: Option<&str>, fallback: &str) -> ForemandResult<String> {
    match today {
        Some(v) => {
            if !is_valid_calendar_date(v) {
                return Err(ForemandError::InvalidParams(format!(
                    "today must be a valid YYYY-MM-DD date, got {v:?}"
                )));
            }
            Ok(v.to_owned())
        }
        None => Ok(fallback.to_owned()),
    }
}

async fn load_repo(core: &DaemonCore, name: &str) -> ForemandResult<RepoRecord> {
    core.store
        .get_repo(name)
        .await?
        .ok_or_else(|| ForemandError::NotFound {
            entity: "repo",
            key: name.to_owned(),
        })
}
