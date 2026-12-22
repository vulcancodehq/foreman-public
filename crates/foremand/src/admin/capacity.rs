use foreman_protocol::{
    CapacityClearParams, CapacityClearResult, CapacityClearRole, CapacityStatusParams,
    CapacityStatusResult, RouteExhaustionDetailView,
};

use super::{DispatchResult, Value, normalize_repo_slug};
use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};
use crate::rpc_dispatch::call;

pub(super) async fn dispatch(core: &DaemonCore, op: &str, params: Value) -> DispatchResult {
    match op {
        "capacity.status" => call!(opt op, params, handle_capacity_status(core)),
        "capacity.clear" => call!(op, params, handle_capacity_clear(core)),
        _ => None,
    }
}

pub async fn handle_capacity_status(
    core: &DaemonCore,
    params: CapacityStatusParams,
) -> ForemandResult<CapacityStatusResult> {
    let repo = params
        .repo
        .as_deref()
        .map(normalize_repo_slug)
        .transpose()?;
    let governor = core.governor.status_view().await?;
    let mut quotas = core.governor.list_repo_quotas().await?;
    if let Some(ref filter) = repo {
        quotas.retain(|q| q.repo == *filter);
    }
    let route_exhaustions = core
        .store
        .list_active_route_exhaustions(core.clock.now_unix())
        .await?
        .into_iter()
        .map(|r| RouteExhaustionDetailView {
            role: r.role,
            harness: r.harness,
            route: r.route,
            reason: r.reason,
            reset_at: r.reset_at,
            marked_at: r.marked_at,
        })
        .collect();
    Ok(CapacityStatusResult {
        repo,
        governor,
        quotas,
        route_exhaustions,
    })
}

pub async fn handle_capacity_clear(
    core: &DaemonCore,
    params: CapacityClearParams,
) -> ForemandResult<CapacityClearResult> {
    if !params.founder {
        return Err(ForemandError::Forbidden(
            "capacity.clear requires founder authority (--founder)".to_owned(),
        ));
    }
    let route = params.route.trim().to_ascii_lowercase();
    if route.is_empty() {
        return Err(ForemandError::InvalidParams(
            "route must not be empty".to_owned(),
        ));
    }
    let role_filter = match params.role {
        None | Some(CapacityClearRole::All) => None,
        Some(role) => Some(role.as_str()),
    };
    let cleared_count = core
        .store
        .clear_route_exhaustions_matching(
            &route,
            role_filter,
            core.clock.now_unix(),
            params.dry_run,
        )
        .await?;
    Ok(CapacityClearResult {
        route,
        role: params.role,
        dry_run: params.dry_run,
        cleared: cleared_count > 0,
        cleared_count,
    })
}
