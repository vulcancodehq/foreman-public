use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;

use foreman_contract::body::valid_foreman_block;
use foreman_contract::config::{ConfigError, ForemanConfig, ResourceAllocate, parse_config};
use foreman_contract::goal::{GoalInput, outside_goal, resolve_goal_with_config};
use foreman_contract::planner::state::{DerivedState, lane_spec};
use foreman_contract::planner::stop::recovery_stop_reason;
use foreman_contract::planner::{
    FootprintConflictRequest, LaneFootprint, PlanInputs, PlanLoad, allocate_sequential_resources,
    check_footprint_conflicts, declares_bounded_run, needs_sequential_allocation, occupied_issues,
    paused_by, plan_with_config,
};
use foreman_contract::snapshot::{Issue, Snapshot};
use foreman_runtime::PrivilegeStrategy;
use foreman_store::{LaneRecord, LaneRoleSelection, PullRecord, RepoRecord, is_active_lane_state};
use tokio::sync::{MutexGuard, OwnedMutexGuard};

use crate::core::{DaemonCore, LoadedRepoState};
use crate::error::{ForemandError, ForemandResult};
use crate::harness::{
    LaneInvocationMode, LaneRole, NativeHarnessInvocation, NativeInvocationRequest,
    NativeRouteRequest, resolve_lane_pair_config,
};
use crate::scheduler::ResolvedRoute;
use crate::snapshot_builder::build_attempt_budgets;

use super::launch::{LaunchAdmission, LaunchExecution};
use super::mirror_auth::AuthoritativeRepoPair;
use super::{LaneLifecycle, LaunchRequest, conflict};

pub(super) struct AdmissionContext {
    snapshot: Snapshot,
    settings: Result<ForemanConfig, ConfigError>,
    pub(super) state: LoadedRepoState,
    today: String,
}

impl AdmissionContext {
    pub(super) fn new(repo: &RepoRecord, state: LoadedRepoState) -> Self {
        let settings = parse_config(repo.config_yaml.as_deref().unwrap_or(""));
        let snapshot = state.build_snapshot_with_config(repo, settings.as_ref().ok());
        let today = state.now_utc.format("%Y-%m-%d").to_string();
        Self {
            snapshot,
            settings,
            state,
            today,
        }
    }

    pub(super) fn settings(&self) -> ForemandResult<&ForemanConfig> {
        self.settings
            .as_ref()
            .map_err(|e| ForemandError::Plan(format!("invalid foreman config: {e}")))
    }

    pub(super) fn check_goal(
        &self,
        goal: Option<&GoalInput>,
        issues: &[u64],
    ) -> ForemandResult<()> {
        if let Some(goal) = goal {
            let scope = resolve_goal_with_config(&self.snapshot, goal, self.settings.as_ref().ok())
                .map_err(|e| ForemandError::Plan(e.to_string()))?;
            if let Some(reason) = issues.iter().find_map(|&issue| outside_goal(&scope, issue)) {
                return Err(ForemandError::OutsideGoal(reason));
            }
        }
        Ok(())
    }

    pub(super) fn check_default_exclude_labels(
        &self,
        core: &DaemonCore,
        goal: Option<&GoalInput>,
        issues: &[u64],
    ) -> ForemandResult<()> {
        let repo = &self.snapshot.repo;
        for &number in issues {
            if let Some(issue) = self.snapshot.issues.iter().find(|row| row.number == number)
                && let Some(reason) = core.excluded_issue_reason(repo, number, &issue.labels, goal)
            {
                return Err(ForemandError::OutsideGoal(reason));
            }
        }
        Ok(())
    }

    fn issue_body(&self, issue: u64) -> Option<&str> {
        let issues = &self.state.issues;
        issues
            .binary_search_by_key(&issue, |row| row.number)
            .ok()
            .map(|i| issues[i].body.as_str())
    }

    pub(super) fn lane_role(&self, issue: u64) -> LaneRole {
        LaneRole::from_issue_body(self.issue_body(issue))
    }

    fn lane_footprint(&self, issue: u64) -> Option<LaneFootprint> {
        let lane = valid_foreman_block(self.issue_body(issue)?)?.lane?;
        Some(lane.into())
    }

    pub(super) fn touches(&self, issue: u64) -> Vec<String> {
        self.issue_body(issue)
            .and_then(valid_foreman_block)
            .and_then(|block| Some(block.lane?.touches))
            .unwrap_or_default()
    }

    fn sequential_lanes(
        &self,
        cfg: &ForemanConfig,
        issues: &[u64],
    ) -> impl Iterator<Item = (u64, LaneFootprint)> {
        issues.iter().filter_map(move |&issue| {
            let footprint = self.lane_footprint(issue)?;
            needs_sequential_allocation(&footprint, cfg).then_some((issue, footprint))
        })
    }

    pub(super) fn needs_resource_tree(&self, issues: &[u64]) -> ForemandResult<bool> {
        let cfg = self.settings()?;
        Ok(cfg
            .serial_resources
            .iter()
            .any(|resource| resource.allocate == ResourceAllocate::Sequential)
            && self.sequential_lanes(cfg, issues).next().is_some())
    }

    pub(super) fn allocate_lane_resources(
        &self,
        issues: &[u64],
        tree_paths: Option<&[String]>,
    ) -> ForemandResult<HashMap<u64, BTreeMap<String, u64>>> {
        let mut allocations = HashMap::new();
        let Some(paths) = tree_paths else {
            return Ok(allocations);
        };
        let cfg = self.settings()?;
        let mut reserved = BTreeMap::new();
        for (issue, footprint) in self.sequential_lanes(cfg, issues) {
            let allocated = allocate_sequential_resources(
                &footprint,
                cfg,
                (&self.snapshot, issue),
                paths,
                &reserved,
            );
            reserved.extend(
                allocated
                    .iter()
                    .map(|(name, &number)| (name.clone(), number)),
            );
            allocations.insert(issue, allocated);
        }
        Ok(allocations)
    }

    pub(super) fn refresh(&mut self, repo: &RepoRecord, state: LoadedRepoState) -> bool {
        let config_changed = self.snapshot.config != repo.config_yaml;
        let today = state.now_utc.format("%Y-%m-%d").to_string();
        let changed = config_changed
            || self.snapshot.default_branch != repo.default_branch
            || self.snapshot.default_branch_sha != repo.default_sha
            || self.today != today
            || self.state.issues != state.issues
            || self.state.relations != state.relations
            || self.state.pulls != state.pulls
            || self.state.lanes != state.lanes
            || self.state.pr_files != state.pr_files
            || self.state.base_comparisons != state.base_comparisons
            || self.state.main_commits != state.main_commits
            || self.state.relation_completeness != state.relation_completeness
            || self.state.repo_catalog != state.repo_catalog;
        if changed {
            if config_changed {
                self.settings = parse_config(repo.config_yaml.as_deref().unwrap_or(""));
            }
            self.snapshot = state.build_snapshot_with_config(repo, self.settings.as_ref().ok());
            self.today = today;
            self.state = state;
        }
        changed
    }
}

#[derive(Clone)]
pub(super) enum PreparedLaneExecution {
    ExplicitCommand { program: PathBuf, args: Vec<String> },
    NativeHarness(Box<NativeHarnessInvocation>),
}

pub(super) struct PlannedIssueLaunch {
    pub(super) role: LaneRole,
    pub(super) resolved_route: ResolvedRoute,
    pub(super) privilege: PrivilegeStrategy,
    pub(super) execution: PreparedLaneExecution,
}

pub(super) struct NewLanePlan {
    pub(super) spawn: PlannedIssueLaunch,
    pub(super) skill: String,
    pub(super) role_selection: Option<LaneRoleSelection>,
}

pub(super) fn validate_launch_issues(issues: &[u64]) -> ForemandResult<()> {
    if issues.is_empty() {
        return Err(ForemandError::InvalidParams(
            "launch requires at least one issue".into(),
        ));
    }
    let mut seen = HashSet::with_capacity(issues.len());
    for &issue in issues {
        if issue == 0 {
            return Err(ForemandError::InvalidParams(
                "issue number must be positive".into(),
            ));
        }
        if !seen.insert(issue) {
            return Err(conflict(format!("duplicate issue #{issue}")));
        }
    }
    Ok(())
}
fn plan_inputs(ctx: &AdmissionContext, running: HashSet<u64>) -> PlanInputs<'static> {
    let mut inputs = PlanInputs::new(ctx.today.clone());
    inputs.running = running.clone();
    inputs.load = Some(PlanLoad {
        capacity: None,
        designer_capacity: None,
        running,
        diagnostics: Vec::new(),
    });
    inputs
}
fn check_unhydrated_open_prs(
    pulls: &[PullRecord],
    pr_files: &HashMap<u64, Vec<String>>,
) -> ForemandResult<()> {
    if let Some(number) = pulls
        .iter()
        .filter(|pr| pr.state.eq_ignore_ascii_case("open") && !pr_files.contains_key(&pr.number))
        .map(|pr| pr.number)
        .min()
    {
        return Err(conflict(format!(
            "PR #{number} files not hydrated for current head"
        )));
    }
    Ok(())
}

pub(super) struct AdmissionGuard<'a> {
    _repo: OwnedMutexGuard<()>,
    _governor: MutexGuard<'a, ()>,
}

impl LaneLifecycle {
    pub(super) async fn prewarm_admission(&self, repo: &str) -> ForemandResult<()> {
        if self.core.tracker_write().is_some()
            && let Some(record) = self.core.store.get_repo(repo).await?
        {
            let issues = self.core.store.list_issues(repo, Some("open")).await?;
            self.core
                .hydrate_repo_base_comparisons(&record, &issues, None)
                .await?;
        }
        Ok(())
    }

    pub(super) async fn lock_admission(&self, repo: &str) -> AdmissionGuard<'_> {
        let governor = self.core.governor.lock_admission().await;
        let repo = self
            .repo_admission_locks
            .get(repo.to_owned())
            .lock_owned()
            .await;
        AdmissionGuard {
            _repo: repo,
            _governor: governor,
        }
    }

    pub(super) async fn load_admission_state(
        &self,
        repo: &str,
    ) -> ForemandResult<(RepoRecord, LoadedRepoState)> {
        let (record, rows) = self.core.store.load_admission_rows(repo).await?;
        let state = self.core.prepare_repo_state(&record, rows, HashMap::new());
        Ok((record, state))
    }

    pub(super) fn evaluate_launch_admission(
        ctx: &AdmissionContext,
        requested: &[u64],
    ) -> ForemandResult<()> {
        let settings = ctx.settings()?;
        for &issue in requested {
            if let Some(ex) = ctx
                .state
                .lanes
                .iter()
                .find(|l| l.issue == issue && is_active_lane_state(l.state))
            {
                return Err(conflict(format!(
                    "issue #{issue} has active lane {} ({})",
                    ex.attempt_id, ex.state
                )));
            }
        }
        let running: HashSet<u64> = ctx
            .state
            .lanes
            .iter()
            .filter(|l| l.state.is_live())
            .map(|l| l.issue)
            .collect();
        let requested_set: HashSet<u64> = requested.iter().copied().collect();
        let comps = ctx.snapshot.base_comparisons.as_ref();
        let mut inputs = plan_inputs(ctx, running);
        inputs.budgets = build_attempt_budgets(&ctx.state.lanes);
        for issue in &ctx.snapshot.issues {
            if lane_spec(issue).is_some_and(|l| comps.and_then(|m| m.get(&l.base)).is_none()) {
                inputs.freshness_unavailable.insert(issue.number);
            } else if !requested_set.contains(&issue.number) {
                inputs.failed.insert(issue.number);
            }
        }
        let (plan, states) = plan_with_config(&ctx.snapshot, &inputs, settings);
        let state_by_num: HashMap<u64, _> =
            states.iter().map(|state| (state.number, state)).collect();
        for &issue in requested {
            let derived = state_by_num
                .get(&issue)
                .ok_or_else(|| conflict(format!("issue #{issue} not launchable")))?;
            if derived.state != DerivedState::Ready {
                return Err(conflict(format!(
                    "issue #{issue} is {} ({})",
                    derived.state.as_str(),
                    derived.reasons.join("; ")
                )));
            }
        }
        check_unhydrated_open_prs(&ctx.state.pulls, &ctx.state.pr_files)?;
        let batch: HashSet<u64> = plan.batch.iter().copied().collect();
        for &issue in requested {
            if batch.contains(&issue) {
                continue;
            }
            let reasons = plan
                .ready
                .iter()
                .find(|r| r.number == issue)
                .map(|r| r.reasons.join("; "))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "not admitted by planner".into());
            return Err(conflict(format!("issue #{issue} not admitted: {reasons}")));
        }
        Ok(())
    }
    pub(super) fn evaluate_resume_admission(
        ctx: &AdmissionContext,
        lane: &LaneRecord,
    ) -> ForemandResult<()> {
        let settings = ctx.settings()?;
        if let Some(other) = ctx.state.lanes.iter().find(|l| {
            l.attempt_id != lane.attempt_id
                && l.issue == lane.issue
                && is_active_lane_state(l.state)
        }) {
            return Err(conflict(format!(
                "issue #{} has active lane {} ({})",
                lane.issue, other.attempt_id, other.state
            )));
        }
        let other_live: Vec<&LaneRecord> = ctx
            .state
            .lanes
            .iter()
            .filter(|l| l.attempt_id != lane.attempt_id && l.state.is_live())
            .collect();
        let other_issues: HashSet<u64> = other_live.iter().map(|l| l.issue).collect();
        let (plan, _) = plan_with_config(
            &ctx.snapshot,
            &plan_inputs(ctx, other_issues.clone()),
            settings,
        );
        check_resume_capacity(ctx, lane.issue, &plan, &other_issues, other_live.len())?;
        check_resume_run_rules(ctx, lane.issue, &other_issues)?;
        check_unhydrated_open_prs(&ctx.state.pulls, &ctx.state.pr_files)?;
        let extra_occupied: HashSet<u64> = ctx
            .state
            .lanes
            .iter()
            .filter(|l| {
                l.attempt_id != lane.attempt_id
                    && l.issue != lane.issue
                    && is_active_lane_state(l.state)
            })
            .map(|l| l.issue)
            .collect();
        if let Some(reason) = check_footprint_conflicts(FootprintConflictRequest {
            snapshot: &ctx.snapshot,
            config: settings,
            issue: lane.issue,
            pr: lane.pr_number,
            extra_occupied_issues: &extra_occupied,
            other_running: &other_issues,
        })
        .into_iter()
        .next()
        {
            return Err(conflict(reason));
        }
        Ok(())
    }
    pub(super) async fn plan_batch_launches(
        &self,
        admitted: &LaunchAdmission,
        req: &LaunchRequest,
        repo_pair: &AuthoritativeRepoPair,
        tree_paths: Option<&[String]>,
    ) -> ForemandResult<Vec<NewLanePlan>> {
        let cfg = &self.core.config;
        let ctx = &admitted.context;
        let roles = match &admitted.execution {
            LaunchExecution::Explicit(program) => {
                return self.plan_explicit_launches(ctx, req, program.clone()).await;
            }
            LaunchExecution::Native(roles) => roles,
        };

        let foreman_cfg = ctx.settings()?;
        let failover_order = &self.core.governor.config().route_failover_order;
        let layers = resolve_lane_pair_config(
            &cfg.pair_system_config_path,
            cfg.pair_user_config_path.as_deref(),
            repo_pair.as_source(),
            foreman_cfg,
            roles.launcher_config(&cfg.roles_file_path, failover_order),
        )?;
        let mut allocations = ctx.allocate_lane_resources(&req.issues, tree_paths)?;
        let exhausted = self.core.governor.active_exhausted_routes().await?;
        let now = self.core.clock.now_unix();
        let mut plans = Vec::with_capacity(req.issues.len());
        for &issue in &req.issues {
            let role = ctx.lane_role(issue);
            let skill = role.skill(foreman_cfg);
            let role_sel = roles.resolve(role, &cfg.roles_file_path)?;
            let (resolved_route, target) = NativeRouteRequest {
                requested_route: &req.route,
                requested_account: req.account,
                required_account: None,
                role_sel: &role_sel,
                foreman_cfg,
                failover_order,
                providers: &roles.providers,
                exhausted_routes: &exhausted,
                now_unix: now,
            }
            .resolve()?;
            let privilege = cfg
                .lane_identity
                .resolve_privilege(resolved_route.account)?;
            let allocated = allocations.remove(&issue).unwrap_or_default();
            let role_selection = target.role_selection();
            let inv = NativeInvocationRequest {
                daemon_cfg: cfg,
                foreman_cfg,
                providers: &roles.providers,
                layers: &layers,
                role,
                target,
                skill,
                repo: &ctx.snapshot.repo,
                issue,
                mode: &LaneInvocationMode::Launch,
                allocations: &allocated,
            }
            .build()?;
            plans.push(NewLanePlan {
                skill: skill.to_owned(),
                role_selection: Some(role_selection),
                spawn: PlannedIssueLaunch {
                    role,
                    resolved_route,
                    privilege,
                    execution: PreparedLaneExecution::NativeHarness(Box::new(inv)),
                },
            });
        }
        Ok(plans)
    }
}

fn check_resume_capacity(
    ctx: &AdmissionContext,
    issue: u64,
    plan: &foreman_contract::planner::Plan,
    other_issues: &HashSet<u64>,
    running_count: usize,
) -> ForemandResult<()> {
    let settings = ctx.settings()?;
    if plan.paused {
        return Err(conflict("repository is paused"));
    }
    let exempt = settings.exempt_issues(&ctx.snapshot.issues);
    if exempt.contains(&issue) {
        return Err(conflict(settings.exempt_refusal(issue)));
    }
    if let Some(&anc) = paused_by(&ctx.snapshot, &exempt).get(&issue) {
        return Err(conflict(format!("issue #{issue} is paused by #{anc}")));
    }
    if plan.recovery.stopped && !plan.recovery.eligible.iter().any(|e| e.issue == issue) {
        return Err(conflict(recovery_stop_reason(&plan.recovery)));
    }
    if let Some(cap) = settings.lanes.max_running
        && running_count >= cap
    {
        return Err(conflict(format!("running limit ({running_count}/{cap})")));
    }
    let occ = occupied_issues(&ctx.snapshot, other_issues);
    if !occ.contains(&issue) && occ.len() >= settings.lanes.max_parallel {
        return Err(conflict(format!(
            "slot limit ({}/{})",
            occ.len(),
            settings.lanes.max_parallel
        )));
    }
    Ok(())
}

fn check_resume_run_rules(
    ctx: &AdmissionContext,
    issue_number: u64,
    other_issues: &HashSet<u64>,
) -> ForemandResult<()> {
    let open_by_num: HashMap<u64, &Issue> =
        ctx.snapshot.issues.iter().map(|i| (i.number, i)).collect();
    if let Some(issue) = open_by_num.get(&issue_number) {
        if issue
            .labels
            .iter()
            .any(|l| l.eq_ignore_ascii_case("foreman: hold"))
        {
            return Err(conflict(format!(
                "issue #{issue_number} is held by `foreman: hold`"
            )));
        }
        if issue
            .labels
            .iter()
            .any(|l| l.eq_ignore_ascii_case("needs: decision"))
        {
            return Err(conflict(format!(
                "issue #{} is gated by `needs: decision`",
                issue_number
            )));
        }
        if let Some(nb) = valid_foreman_block(&issue.body).and_then(|b| b.not_before)
            && nb.as_str() > ctx.today.as_str()
        {
            return Err(conflict(format!(
                "issue #{} is deferred until not_before {nb}",
                issue_number
            )));
        }
    }
    if open_by_num
        .get(&issue_number)
        .is_some_and(|i| declares_bounded_run(&i.body))
        && !other_issues.is_empty()
    {
        return Err(conflict("bounded run needs an idle machine"));
    }
    let mut sorted_live: Vec<u64> = other_issues.iter().copied().collect();
    sorted_live.sort_unstable();
    for &n in &sorted_live {
        if open_by_num
            .get(&n)
            .is_some_and(|i| declares_bounded_run(&i.body))
        {
            return Err(conflict(format!("exclusive run by #{n}")));
        }
    }
    Ok(())
}
