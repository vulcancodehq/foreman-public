use std::collections::{HashMap, HashSet};

use foreman_contract::config::{ForemanConfig, explain_config_rows, parse_config};
use foreman_contract::planner::state::{DerivedState, derive_states};
use foreman_contract::report::format_state;
use foreman_host_config::roles::{ExplainedRoute, ProviderRouteSource, explain_lane_roles};
use foreman_protocol::{
    ConfigExplainRow, ConfigExplainStatus, LaneAccount, RepoConfigParams, RepoConfigResult,
    RepoLaneRow, RepoLanesParams, RepoLanesResult, RepoStateIssueRow, RepoStateParams,
    RepoStateResult,
};
use foreman_store::{LaneRecord, format_rfc3339_utc};

use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};
use crate::harness::{LaneRouteTarget, NativeRouteRequest, ResolvedRoleSelection};

use super::{load_repo, normalize_repo, validate_today};

pub(super) fn lane_to_row(lane: LaneRecord) -> RepoLaneRow {
    RepoLaneRow {
        attempt_id: lane.attempt_id,
        repo: lane.repo,
        issue: lane.issue,
        attempt_num: lane.attempt_num,
        state: lane.state,
        route: lane.route,
        account: lane.account,
        skill: lane.skill,
        pid: lane.pid,
        thread_id: lane.thread_id,
        workspace_path: lane.workspace_path,
        port_base: lane.port_base,
        pr_number: lane.pr_number,
        exit_cause: lane.exit_cause,
        started_at: format_rfc3339_utc(lane.started_at),
        ended_at: lane.ended_at.map(format_rfc3339_utc),
    }
}

pub(super) async fn handle_repo_state(
    core: &DaemonCore,
    p: RepoStateParams,
) -> ForemandResult<RepoStateResult> {
    let slug = normalize_repo(&p.repo)?;
    let name = slug.as_str();
    let repo_rec = load_repo(core, name).await?;
    let loaded = core
        .load_repo_state_with_freshness(&repo_rec, false, p.config_yaml.as_deref())
        .await?;
    let snapshot = loaded.build_snapshot(&repo_rec);
    let default_today = snapshot.fetched_at.get(..10).unwrap_or("1970-01-01");
    let today = validate_today(p.today.as_deref(), default_today)?;
    let running: HashSet<u64> = loaded
        .lanes
        .iter()
        .filter(|l| l.state.is_live())
        .map(|l| l.issue)
        .collect();
    let derived = derive_states(&snapshot, p.config_yaml.as_deref(), &running, &today, None);
    let rendered = format_state(&snapshot, &today, &derived);
    let title_by_num: HashMap<u64, &str> = snapshot
        .issues
        .iter()
        .map(|i| (i.number, i.title.as_str()))
        .collect();
    let has_invalid = derived.iter().any(|d| d.state == DerivedState::Invalid);
    let issues = derived
        .into_iter()
        .map(|d| RepoStateIssueRow {
            number: d.number,
            title: title_by_num
                .get(&d.number)
                .copied()
                .unwrap_or("")
                .to_owned(),
            state: d.state,
            reasons: d.reasons,
            design_product: d.design.map(|x| x.product),
        })
        .collect();

    Ok(RepoStateResult {
        repo: snapshot.repo,
        today,
        has_invalid,
        issues,
        rendered,
    })
}

pub(super) async fn handle_repo_lanes(
    core: &DaemonCore,
    p: RepoLanesParams,
) -> ForemandResult<RepoLanesResult> {
    let slug = normalize_repo(&p.repo)?;
    let name = slug.as_str();
    load_repo(core, name).await?;
    let rows = if p.all {
        core.store.list_lanes_for_repo(name).await?
    } else {
        core.store.list_active_lanes(Some(name)).await?
    };
    Ok(RepoLanesResult {
        repo: name.to_owned(),
        all: p.all,
        lanes: rows.into_iter().map(lane_to_row).collect(),
    })
}

pub(super) async fn handle_repo_config(
    core: &DaemonCore,
    p: RepoConfigParams,
) -> ForemandResult<RepoConfigResult> {
    let route = p.route.as_deref().map(str::trim);
    if route.is_some_and(|route| !p.explain || route.is_empty()) {
        return Err(ForemandError::InvalidParams(
            "route requires explain and a non-blank value".into(),
        ));
    }
    let slug = normalize_repo(&p.repo)?;
    let name = slug.as_str();
    let repo_rec = load_repo(core, name).await?;
    let source = ".github/foreman.yml".to_owned();
    let parsed = repo_rec
        .config_yaml
        .as_deref()
        .map(|yaml| parse_config(yaml).map(|config| (yaml, config)));
    let mut result = match &parsed {
        None => RepoConfigResult {
            repo: name.to_owned(),
            status: ConfigExplainStatus::Missing,
            source: source.clone(),
            config_sha: repo_rec.config_sha,
            config: None,
            rows: Vec::new(),
            error: Some("repository has no stored .github/foreman.yml".to_owned()),
        },
        Some(Ok((yaml, parsed))) => {
            let rows = if p.explain {
                explain_config_rows(parsed, Some(yaml), &source)
            } else {
                Vec::new()
            };
            let config_val = serde_json::to_value(parsed).ok();
            RepoConfigResult {
                repo: name.to_owned(),
                status: ConfigExplainStatus::Ok,
                source: source.clone(),
                config_sha: repo_rec.config_sha,
                config: config_val,
                rows,
                error: None,
            }
        }
        Some(Err(err)) => RepoConfigResult {
            repo: name.to_owned(),
            status: ConfigExplainStatus::Invalid,
            source: source.clone(),
            config_sha: repo_rec.config_sha,
            config: None,
            rows: Vec::new(),
            error: Some(err.to_string()),
        },
    };
    if p.explain {
        let config = parsed
            .as_ref()
            .and_then(|res| res.as_ref().ok())
            .map(|(_, cfg)| cfg);
        result
            .rows
            .extend(explain_native_roles(core, config, route.unwrap_or("default"), &source).await?);
    }
    Ok(result)
}

async fn explain_native_roles(
    core: &DaemonCore,
    config: Option<&ForemanConfig>,
    requested_route: &str,
    source: &str,
) -> ForemandResult<Vec<ConfigExplainRow>> {
    let roles_path = &core.config.roles_file_path;
    let roles_source = roles_path.to_string_lossy();
    let providers = core.config.read_providers();
    let providers_source = core.config.providers_file_path.to_string_lossy();
    let exhausted_routes = if config.is_some() {
        core.governor.active_exhausted_routes().await?
    } else {
        HashMap::new()
    };
    let now_unix = core.clock.now_unix();
    Ok(explain_lane_roles(
        roles_path,
        core.config.roles_file_owner_uid(),
        |choices, provider_routes| {
            let Some(foreman_cfg) = config else {
                return (source, Err(format!("{source} is missing or invalid")));
            };
            let providers = match &providers {
                Ok(providers) => providers,
                Err(err) => return (providers_source.as_ref(), Err(err.to_string())),
            };
            let selection = ResolvedRoleSelection::Implementer {
                choices,
                provider_routes,
                recorded: None,
                roles_path,
            };
            let request = NativeRouteRequest {
                requested_route,
                requested_account: LaneAccount::Primary,
                required_account: None,
                role_sel: &selection,
                foreman_cfg,
                providers,
                failover_order: &core.governor.config().route_failover_order,
                exhausted_routes: &exhausted_routes,
                now_unix,
            };
            let source_of = |declared| match declared {
                ProviderRouteSource::RolesFile => roles_source.as_ref(),
                ProviderRouteSource::RepoConfig => source,
            };
            match request.resolve() {
                Ok((resolved, target)) => {
                    let declared = match &target {
                        LaneRouteTarget::Primary { .. } => ProviderRouteSource::RolesFile,
                        LaneRouteTarget::ProviderRoute { route, .. } => route.source,
                    };
                    (
                        source_of(declared),
                        Ok(ExplainedRoute {
                            route: resolved.route,
                            model: target.model().to_owned(),
                            effort: target.effort().map(str::to_owned),
                        }),
                    )
                }
                Err(err) => {
                    let source = source_of(request.requested_source());
                    (source, Err(format!("{source}: {err}")))
                }
            }
        },
    ))
}
