use std::borrow::Cow;
use std::collections::HashMap;

use foreman_protocol::{LaneAccount, RouteExhaustionReportParams, RouteExhaustionView};
use foreman_store::RouteExhaustionRecord;
use tracing::debug;

use super::ResourceGovernor;
use crate::error::{ForemandError, ForemandResult};
use crate::harness::{
    ExhaustionMarks, ROUTED_GROUP_ALIASES, blocked_until, is_routed_group_alias, later_reset,
    primary_blocked_until,
};

const ROUTE_EXHAUSTION_ROLE: &str = "implementer";
const ROUTE_EXHAUSTION_HARNESS: &str = "governor";

/// Applies the marks to a route of an explicit lane program, which has no declared provider.
fn explicit_blocked_until(
    marks: &ExhaustionMarks,
    route: &str,
    account: LaneAccount,
) -> Option<Option<i64>> {
    let is_group = is_routed_group_alias(route);
    if account == LaneAccount::Primary && !is_group {
        return primary_blocked_until(marks, route);
    }
    let named = (!is_group).then(|| [route.into(), format!("route:{route}").into()]);
    blocked_until(
        marks,
        ROUTED_GROUP_ALIASES
            .map(Cow::from)
            .into_iter()
            .chain(named.into_iter().flatten()),
    )
}

/// Resolved route and execution account selected by the cross-repo quota router.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedRoute {
    pub route: String,
    pub account: LaneAccount,
    pub failed_over: bool,
}

impl ResourceGovernor {
    async fn active_exhausted_map(&self, now: i64) -> ForemandResult<ExhaustionMarks> {
        let active_exhaustions = self.store.list_active_route_exhaustions(now).await?;
        let mut exhausted_reset = ExhaustionMarks::new();
        for rec in &active_exhaustions {
            let key = rec.route.trim().to_ascii_lowercase();
            exhausted_reset
                .entry(key)
                .and_modify(|cur| *cur = later_reset(*cur, rec.reset_at))
                .or_insert(rec.reset_at);
        }
        Ok(exhausted_reset)
    }

    /// Returns a map of canonical lowercase route names currently exhausted at the governor clock,
    /// mapped to the `reset_at` Unix timestamp of the last mark to end, or `None` if any has none.
    pub async fn active_exhausted_routes(&self) -> ForemandResult<HashMap<String, Option<i64>>> {
        let now = self.clock.now_unix();
        self.active_exhausted_map(now).await
    }

    /// Selects the requested route when available, or follows the configured failover order.
    /// A required account restricts routing for an existing workspace. An explicit routed
    /// request also stays on the routed account. If all eligible routes are exhausted,
    /// `retry_at` is the earliest known reset or 60 seconds from now.
    pub async fn resolve_route(
        &self,
        requested_route: &str,
        requested_account: LaneAccount,
        required_account: Option<LaneAccount>,
    ) -> ForemandResult<ResolvedRoute> {
        let now = self.clock.now_unix();
        let exhausted = self.active_exhausted_map(now).await?;
        let requested = requested_route.trim();
        let is_default = requested.eq_ignore_ascii_case("default");
        let account_filter = required_account
            .or((requested_account == LaneAccount::Routed).then_some(LaneAccount::Routed));

        let requested_reset = explicit_blocked_until(
            &exhausted,
            requested,
            account_filter.unwrap_or(requested_account),
        );
        if (!is_default && requested_reset.is_none())
            || (is_default && self.config.route_failover_order.is_empty())
        {
            return Ok(ResolvedRoute {
                route: requested.to_owned(),
                account: account_filter.unwrap_or(requested_account),
                failed_over: false,
            });
        }

        let mut earliest_reset = if is_default {
            None
        } else {
            requested_reset.flatten()
        };
        let mut failed_over = !is_default;
        for entry in self
            .config
            .route_failover_order
            .iter()
            .filter(|entry| account_filter.is_none_or(|account| entry.account == account))
        {
            if let Some(reset) = explicit_blocked_until(&exhausted, &entry.route, entry.account) {
                failed_over = true;
                earliest_reset = earliest_reset.into_iter().chain(reset).min();
                continue;
            }
            if !is_default {
                debug!(
                    requested,
                    selected = %entry.route,
                    account = %entry.account,
                    "failing over from exhausted route"
                );
            }
            return Ok(ResolvedRoute {
                route: entry.route.clone(),
                account: entry.account,
                failed_over,
            });
        }

        let retry_at = earliest_reset.unwrap_or_else(|| now.saturating_add(60));
        Err(ForemandError::ConcurrencyLimit {
            message: format!("all configured routes are exhausted (requested {requested:?})"),
            retry_at: Some(retry_at),
        })
    }

    /// Records a cross-repo route exhaustion window (`retry_after_secs > 0`).
    pub async fn report_route_exhaustion(
        &self,
        params: RouteExhaustionReportParams,
    ) -> ForemandResult<RouteExhaustionView> {
        let route = params.route.trim().to_ascii_lowercase();
        if route.is_empty() {
            return Err(ForemandError::InvalidParams(
                "route must not be empty".to_owned(),
            ));
        }
        let reason = params.reason.trim().to_owned();
        if reason.is_empty() {
            return Err(ForemandError::InvalidParams(
                "reason must not be empty".to_owned(),
            ));
        }
        if params.retry_after_secs == 0 {
            return Err(ForemandError::InvalidParams(
                "retry_after_secs must be positive".to_owned(),
            ));
        }
        let now = self.clock.now_unix();
        let reset_at =
            Some(now.saturating_add(i64::try_from(params.retry_after_secs).unwrap_or(i64::MAX)));
        let rec = RouteExhaustionRecord {
            role: ROUTE_EXHAUSTION_ROLE.to_owned(),
            harness: ROUTE_EXHAUSTION_HARNESS.to_owned(),
            route: route.clone(),
            reason: reason.clone(),
            reset_at,
            marked_at: now,
        };
        self.store.upsert_route_exhaustion(rec).await?;
        Ok(RouteExhaustionView {
            route,
            reason,
            reset_at,
            marked_at: now,
        })
    }
}
