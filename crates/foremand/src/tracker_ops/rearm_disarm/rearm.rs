use std::collections::HashMap;

use foreman_contract::config::{ForemanConfig, MergeMethod};
use foreman_contract::evidence::{EvidenceRepeat, failure_reasons};
use foreman_contract::lint::{RuleId, lint_snapshot};
use foreman_contract::planner::state::design_for;
use foreman_protocol::{
    AuthorityAction, AuthorityDecisionKind, EXIT_FINDINGS, EXIT_OK, EXIT_USAGE_OR_ERROR,
    IssueRelationKind, LaneState, MergeableLocal, RearmAction, RearmEntry, RearmParams,
    RearmResult,
};
use foreman_store::{IssueRecord, IssueRelation, LaneRecord, PullRecord, RepoRecord};
use tracing::warn;

use crate::core::{DaemonCore, LoadedRepoState};
use crate::error::ForemandResult;
use crate::github_gateway::{DisarmState, GitHubGateway, LivePull};
use crate::tracker_body::branch_issue;
use crate::tracker_ops::{
    apply_live_pull, design::is_trusted_design, eval_authority, has_label, invalid, is_open,
    load_repo, norm_repo, parse_repo_cfg, require_pos, trusted_design_block,
};

use super::{
    AutoMerge, AutoMergeFailure, AutoMergeOutcome, LandingRoute, automatic_arming_refusal,
    change_auto_merge, record_live_armed,
};

const BLOCKING_GATES: [&str; 4] = [
    "needs: approval",
    "needs: decision",
    "needs: human",
    "foreman: hold",
];

pub async fn handle_rearm(core: &DaemonCore, params: RearmParams) -> ForemandResult<RearmResult> {
    let repo = norm_repo(&params.repo)?;
    validate_request(&params)?;

    let repo_rec = load_repo(core, &repo).await?;
    let state = core.load_repo_state(&repo_rec, false).await?;
    let cfg = parse_repo_cfg(&repo_rec)?;
    let sweep = RearmSweep {
        params: &params,
        gates: ArmingGates::new(&repo_rec, &state, cfg.as_ref()),
    };

    let mut results = Vec::new();
    let mut had_runtime_error = false;
    for pull in state
        .pulls
        .iter()
        .filter(|p| is_open(&p.state) && params.pr.is_none_or(|wanted| p.number == wanted))
    {
        let (entry, failed) = sweep.rearm(core, pull).await?;
        had_runtime_error |= failed;
        results.push(entry);
    }
    if let Some(wanted) = params.pr
        && results.is_empty()
    {
        results.push(sweep.entry(
            wanted,
            None,
            RearmAction::Refused,
            "PR is not open or not found",
        ));
    }
    let exit_code = if had_runtime_error {
        EXIT_USAGE_OR_ERROR
    } else if results.iter().any(|e| e.action == RearmAction::Refused) {
        EXIT_FINDINGS
    } else {
        EXIT_OK
    };
    Ok(RearmResult {
        repo,
        results,
        exit_code,
    })
}

fn validate_request(params: &RearmParams) -> ForemandResult<()> {
    if let Some(p) = params.pr {
        require_pos(p, "--pr")?;
    }
    if params.environment_resolved && params.performance_measured {
        return Err(invalid(
            "--performance-measured cannot be combined with --environment-resolved",
        ));
    }
    if (params.environment_resolved || params.performance_measured) && params.pr.is_none() {
        return Err(invalid(
            "--environment-resolved and --performance-measured require --pr",
        ));
    }
    if params.confirm_unlinked.is_confirmed() && params.pr.is_none() {
        return Err(invalid("--confirm-unlinked requires --pr"));
    }
    Ok(())
}

struct RearmSweep<'a> {
    params: &'a RearmParams,
    gates: ArmingGates<'a>,
}

impl RearmSweep<'_> {
    fn entry(
        &self,
        pr: u64,
        issue: Option<u64>,
        action: RearmAction,
        reason: impl Into<String>,
    ) -> RearmEntry {
        RearmEntry {
            dry_run: self.params.dry_run,
            pr,
            issue,
            action,
            reason: reason.into(),
            planned_op: None,
        }
    }

    async fn read_pull(
        &self,
        github: &GitHubGateway<'_>,
        number: u64,
    ) -> ForemandResult<(LivePull, Option<DisarmState>)> {
        if self.params.pr.is_some() {
            return Ok((github.live_pull(number).await?, None));
        }
        let (live, disarm) = github.arming_pull(number).await?;
        Ok((live, Some(disarm)))
    }

    async fn load_live_rearm(
        &self,
        core: &DaemonCore,
        pull: &mut PullRecord,
    ) -> ForemandResult<Result<(Option<String>, i64, Option<DisarmState>), (RearmEntry, bool)>>
    {
        if self.params.dry_run && core.tracker_write().is_none() {
            let unchecked = self.params.pr.is_none().then_some(DisarmState::Unknown);
            return Ok(Ok((None, 0, unchecked)));
        }
        let number = pull.number;
        let github = GitHubGateway::for_repo(core, &pull.repo)?;
        match self.read_pull(&github, number).await {
            Ok((live, disarm)) => {
                core.confirm_head(pull, &live.head_sha, live.updated_at);
                apply_live_pull(pull, &live);
                if !self.params.dry_run && is_open(&pull.state) && pull.auto_merge {
                    record_live_armed(core, pull, live.updated_at, None).await?;
                }
                if !live.closing_issues_complete {
                    let reason = format!(
                        "PR #{number} closing issue references are incomplete or truncated on GitHub"
                    );
                    return Ok(Err((
                        self.entry(number, None, RearmAction::Refused, reason),
                        false,
                    )));
                }
                Ok(Ok((live.body, live.updated_at, disarm)))
            }
            Err(err) => Ok(Err((
                self.entry(number, None, RearmAction::Refused, err.to_string()),
                true,
            ))),
        }
    }

    async fn rearm(
        &self,
        core: &DaemonCore,
        listed: &PullRecord,
    ) -> ForemandResult<(RearmEntry, bool)> {
        let number = listed.number;
        let lock = core.pr_lock(&listed.repo, number);
        let _guard = lock.lock().await;
        let Some(mut pull) = core.store.get_pull(&listed.repo, number).await? else {
            return Ok((
                self.entry(
                    number,
                    None,
                    RearmAction::Refused,
                    "PR is not open or not found",
                ),
                false,
            ));
        };
        let (body, read_at, disarm) = match self.load_live_rearm(core, &mut pull).await? {
            Ok(loaded) => loaded,
            Err(early) => return Ok(early),
        };
        if !is_open(&pull.state) {
            let reason = format!("PR #{number} is {}", pull.state);
            return Ok((
                self.entry(number, None, RearmAction::Refused, reason),
                false,
            ));
        }
        let mode = ArmingMode::Rearm(self.params, disarm.as_ref());
        let plan = match self
            .gates
            .authorize(core, &pull, body.as_deref(), mode)
            .await?
        {
            Ok(plan) => plan,
            Err(gate) => {
                return Ok((
                    self.entry(number, gate.issue, gate.action, gate.reason),
                    false,
                ));
            }
        };
        let (issue, method) = (plan.lane.issue, plan.method);

        let refused = |failure: &AutoMergeFailure| {
            let reason = failure.to_string();
            let entry = self.entry(number, Some(issue), RearmAction::Refused, reason);
            (entry, matches!(failure, AutoMergeFailure::Undecided(_)))
        };
        let mut entry = self.entry(number, Some(issue), RearmAction::Armed, "safe to re-arm");
        if self.params.dry_run {
            match preview_landing(core, &pull, method).await {
                Ok(op) => entry.planned_op = Some(op),
                Err(failure) => return Ok(refused(&failure)),
            }
        } else {
            match change_auto_merge(
                core,
                &mut pull,
                read_at,
                AutoMerge::Enable {
                    method,
                    required_checks: plan.required_checks.clone(),
                },
            )
            .await?
            {
                Ok(AutoMergeOutcome::Merged) => entry.reason = "merged already-clean PR".into(),
                Ok(_) => {}
                Err(failure) => return Ok(refused(&failure)),
            }
            bind_armed_pull(core, plan.lane, number).await;
        }
        Ok((entry, false))
    }
}

async fn preview_landing(
    core: &DaemonCore,
    pull: &PullRecord,
    method: MergeMethod,
) -> Result<String, AutoMergeFailure> {
    let route = core.landing_route(pull).await?;
    let (arm, merge) = match route.require_method(method)? {
        LandingRoute::ControlPlane => ("GRAPHQL enablePullRequestAutoMerge", "mergePullRequest"),
        LandingRoute::Relay => ("RPC relay.workflow_land enable_auto_merge", "merge_now"),
    };
    let (target, head) = (format!("{}#{}", pull.repo, pull.number), &pull.head_sha);
    let method = method.as_str();
    Ok(format!(
        "{arm} {target} method={method} head={head} ({merge} if already CLEAN)"
    ))
}

async fn bind_armed_pull(core: &DaemonCore, lane: &LaneRecord, number: u64) {
    if lane.pr_number.is_some() {
        return;
    }
    let bound = core.store.bind_armed_lane_pr(&lane.attempt_id, number);
    if let Err(error) = bound.await {
        warn!(attempt_id = %lane.attempt_id, number, %error, "could not bind the armed PR to its lane");
    }
}

#[derive(Clone, Copy)]
pub(crate) enum ArmingMode<'a> {
    AfterReview(&'a DisarmState),
    /// Carries the PR's history unless the caller named the PR, which overrides any disarm.
    Rearm(&'a RearmParams, Option<&'a DisarmState>),
}

pub(crate) struct ArmingPlan<'a> {
    pub lane: &'a LaneRecord,
    pub method: MergeMethod,
    pub required_checks: Vec<String>,
    pub closing: Vec<u64>,
}

pub(crate) struct ArmingRefusal {
    pub(crate) issue: Option<u64>,
    action: RearmAction,
    pub reason: String,
    pub(crate) uncorroborated: bool,
}

pub(crate) struct ArmingGates<'a> {
    cfg: Result<&'a ForemanConfig, String>,
    lanes: &'a [LaneRecord],
    pulls: &'a [PullRecord],
    by_num: HashMap<u64, &'a IssueRecord>,
    paused: bool,
    relations: &'a [IssueRelation],
}

impl<'a> ArmingGates<'a> {
    pub(crate) fn new(
        repo: &RepoRecord,
        state: &'a LoadedRepoState,
        cfg: Option<&'a ForemanConfig>,
    ) -> Self {
        let catalog_usable = state
            .repo_catalog
            .as_ref()
            .is_some_and(|catalog| catalog.usable_for(&repo.default_branch));
        let repo_refusal = if catalog_usable {
            lint_snapshot(&state.build_snapshot(repo), None)
                .findings
                .into_iter()
                .find(|f| {
                    matches!(
                        f.rule,
                        RuleId::ConfigMissing
                            | RuleId::ConfigInvalid
                            | RuleId::AutoMergeNotAllowed
                            | RuleId::MergeCheckNotRequired
                    )
                })
                .map(|f| format!("{}: {}", f.rule.as_str(), f.message))
        } else {
            Some("repo-catalog-unavailable: repository catalog metadata is unavailable or incomplete".into())
        };
        let by_num: HashMap<_, _> = state.issues.iter().map(|i| (i.number, i)).collect();
        let paused = cfg
            .and_then(|c| c.control_issue)
            .and_then(|cid| by_num.get(&cid))
            .is_some_and(|ctrl| has_label(&ctrl.labels, "foreman: paused"));
        let cfg = match (repo_refusal, cfg) {
            (Some(reason), _) => Err(reason),
            (None, Some(cfg)) if cfg.merge.auto => Ok(cfg),
            (None, Some(_)) => Err("merge.auto is false".into()),
            (None, None) => Err("config-missing: repository has no foreman config".into()),
        };
        Self {
            cfg,
            lanes: &state.lanes,
            pulls: &state.pulls,
            by_num,
            paused,
            relations: &state.relations,
        }
    }

    pub(crate) fn issue(&self, number: u64) -> Option<&'a IssueRecord> {
        self.by_num.get(&number).copied()
    }

    pub(crate) async fn authorize(
        &self,
        core: &DaemonCore,
        pull: &PullRecord,
        body: Option<&str>,
        mode: ArmingMode<'_>,
    ) -> ForemandResult<Result<ArmingPlan<'a>, ArmingRefusal>> {
        if let Err(refusal) = core.refuse_pr_only("arming auto-merge") {
            return Ok(Err(ArmingRefusal {
                issue: None,
                action: RearmAction::Refused,
                reason: refusal.to_string(),
                uncorroborated: false,
            }));
        }
        let plan = match self.plan(pull, body, mode) {
            Ok(plan) => plan,
            Err(refusal) => return Ok(Err(refusal)),
        };
        if let Some(refusal) = check_pull_provenance(core, pull, plan.lane, mode).await? {
            return Ok(Err(refusal));
        }
        if let Some(issue) = self.issue(plan.lane.issue)
            && let Some(product) = design_for(&issue.body)
            && (trusted_design_block(&issue.body, issue.issue_type.as_deref(), &issue.labels)
                .is_none()
                || eval_authority(
                    core,
                    &pull.repo,
                    AuthorityAction::DesignApproval,
                    Some(product),
                    None,
                )
                .await?
                .decision
                    != AuthorityDecisionKind::Allow)
        {
            let issue = plan.lane.issue;
            return Ok(Err(ArmingRefusal {
                issue: Some(issue),
                action: RearmAction::Skipped,
                reason: format!("Design issue #{issue} requires the founder's approval"),
                uncorroborated: false,
            }));
        }
        if let ArmingMode::AfterReview(disarm) | ArmingMode::Rearm(_, Some(disarm)) = mode
            && let Some(reason) = automatic_arming_refusal(core, pull, disarm).await?
        {
            return Ok(Err(ArmingRefusal {
                issue: Some(plan.lane.issue),
                action: RearmAction::Skipped,
                reason,
                uncorroborated: false,
            }));
        }
        Ok(Ok(plan))
    }

    fn plan(
        &self,
        pull: &PullRecord,
        body: Option<&str>,
        mode: ArmingMode<'_>,
    ) -> Result<ArmingPlan<'a>, ArmingRefusal> {
        let closing = self.closing_issues(pull);
        let laned: Vec<_> = closing
            .iter()
            .filter_map(|&issue| self.latest_open_lane(issue))
            .collect();
        let primary = laned.first().map(|lane| lane.issue);
        let refused = |reason| ArmingRefusal {
            issue: primary,
            action: RearmAction::Refused,
            reason,
            uncorroborated: false,
        };
        let skipped = |reason| ArmingRefusal {
            issue: primary,
            action: RearmAction::Skipped,
            reason,
            uncorroborated: false,
        };

        let cfg = self
            .cfg
            .as_ref()
            .map_err(|reason| refused(reason.clone()))?;
        if pull.draft {
            return Err(refused("PR is a draft".into()));
        }
        if pull.auto_merge && matches!(mode, ArmingMode::Rearm(..)) {
            return Err(skipped("auto-merge is already armed".into()));
        }
        let lane = match laned.as_slice() {
            [] => return Err(skipped("no open closing issue has a lane".into())),
            [one] => *one,
            _ => {
                return Err(ArmingRefusal {
                    issue: None,
                    action: RearmAction::Refused,
                    reason: "PR closes multiple issues with lanes".into(),
                    uncorroborated: false,
                });
            }
        };
        let issue = lane.issue;
        if let Some(reason) = mode.lane_skip_reason(lane, pull.number) {
            return Err(skipped(reason));
        }
        if let Some(reason) =
            failure_reasons(body, &pull.head_sha, EvidenceRepeat::from_config(cfg))
                .into_iter()
                .next()
        {
            return Err(refused(reason));
        }
        if let Some(reason) = self.closing_issue_refusal(&closing) {
            return Err(refused(reason));
        }
        if self.paused {
            return Err(refused("foreman is paused".into()));
        }
        if pull.mergeable_local == MergeableLocal::Conflicting {
            return Err(refused("PR has a merge conflict".into()));
        }
        if let Some(other) = self.duplicate_pull(pull.number, issue) {
            return Err(refused(format!(
                "PR #{} also closes issue #{issue}",
                other.number
            )));
        }
        Ok(ArmingPlan {
            lane,
            method: cfg.merge.method,
            required_checks: cfg.merge.required_checks.clone(),
            closing,
        })
    }

    fn duplicate_pull(&self, number: u64, issue: u64) -> Option<&PullRecord> {
        self.pulls.iter().find(|pull| {
            pull.number != number
                && is_open(&pull.state)
                && (pull.closing_issues.contains(&issue)
                    || (pull.closing_issues.is_empty()
                        && branch_issue(&pull.branch) == Some(issue)))
        })
    }

    fn latest_open_lane(&self, issue: u64) -> Option<&'a LaneRecord> {
        self.by_num.get(&issue).filter(|i| is_open(&i.state))?;
        self.lanes
            .iter()
            .filter(|l| l.issue == issue)
            .max_by_key(|l| l.attempt_num)
    }

    fn closing_issues(&self, pull: &PullRecord) -> Vec<u64> {
        let mut closing = pull.closing_issues.clone();
        if closing.is_empty()
            && let Some(number) = branch_issue(&pull.branch)
            && self.lanes.iter().any(|l| l.issue == number)
        {
            closing.push(number);
        }
        closing
    }

    fn closing_issue_refusal(&self, closing: &[u64]) -> Option<String> {
        if let Some((number, gate)) = closing.iter().find_map(|number| {
            let issue = self.by_num.get(number)?;
            BLOCKING_GATES
                .iter()
                .find(|gate| has_label(&issue.labels, gate))
                .map(|gate| (number, gate))
        }) {
            return Some(format!("closing issue #{number} has {gate}"));
        }
        closing.iter().find_map(|number| {
            let design = self
                .relations
                .iter()
                .filter(|r| {
                    r.kind == IssueRelationKind::BlockedBy && r.parent_or_blocked == *number
                })
                .filter_map(|r| self.by_num.get(&r.child_or_blocker))
                .find(|child| {
                    is_open(&child.state)
                        && is_trusted_design(child.issue_type.as_deref(), &child.labels)
                        && design_for(&child.body) == Some(*number)
                })?;
            Some(format!(
                "design_pending: closing issue #{number} is blocked by open design #{}",
                design.number
            ))
        })
    }
}

impl ArmingMode<'_> {
    fn lane_skip_reason(self, lane: &LaneRecord, pr_number: u64) -> Option<String> {
        let (cause, reason) = match self {
            Self::Rearm(p, _) if p.performance_measured => (
                "performance",
                "lane is not a measured performance hand-back",
            ),
            Self::Rearm(p, _) if p.environment_resolved => (
                "missing_environment",
                "lane is not a missing-environment hand-back",
            ),
            _ => {
                let confirmed = matches!(
                    self,
                    Self::Rearm(params, _) if params.pr.is_some() && params.confirm_unlinked.is_confirmed()
                );
                return match lane.state {
                    LaneState::Running | LaneState::Resuming
                        if !confirmed && lane.pr_number.is_some_and(|pr| pr != pr_number) =>
                    {
                        Some("lane is attached to another PR".into())
                    }
                    LaneState::Running | LaneState::Resuming => None,
                    LaneState::ParkedArmed
                        if matches!(self, Self::Rearm(..))
                            && !confirmed
                            && lane.pr_number.is_some_and(|pr| pr != pr_number) =>
                    {
                        Some("lane is attached to another PR".into())
                    }
                    LaneState::ParkedArmed if matches!(self, Self::Rearm(..)) => None,
                    state => Some(format!("lane state is {state}")),
                };
            }
        };
        (lane.state != LaneState::Exited
            || !lane
                .exit_cause
                .as_deref()
                .is_some_and(|s| s.contains(cause)))
        .then(|| reason.to_owned())
    }
}

fn provenance_refusal_action(mode: ArmingMode<'_>) -> RearmAction {
    match mode {
        ArmingMode::Rearm(params, _) if params.pr.is_some() => RearmAction::Refused,
        _ => RearmAction::Skipped,
    }
}

async fn check_pull_provenance(
    core: &DaemonCore,
    pull: &PullRecord,
    lane: &LaneRecord,
    mode: ArmingMode<'_>,
) -> ForemandResult<Option<ArmingRefusal>> {
    if lane.pr_number == Some(pull.number)
        || matches!(
            mode,
            ArmingMode::Rearm(params, _) if params.pr.is_some() && params.confirm_unlinked.is_confirmed()
        )
    {
        return Ok(None);
    }
    let corroborated = match core
        .review_corroborates_attempt(&pull.repo, pull.number, &pull.head_sha, &lane.attempt_id)
        .await
    {
        Ok(yes) => yes,
        Err(error) if matches!(mode, ArmingMode::AfterReview(_)) => return Err(error),
        Err(error) => {
            warn!(
                repo = %pull.repo,
                pr = pull.number,
                attempt_id = %lane.attempt_id,
                %error,
                "could not verify local reviewer provenance for unbound PR"
            );
            return Ok(Some(ArmingRefusal {
                issue: Some(lane.issue),
                action: provenance_refusal_action(mode),
                reason: format!(
                    "could not verify local reviewer provenance for PR #{}: {error}",
                    pull.number
                ),
                uncorroborated: false,
            }));
        }
    };
    if corroborated {
        return Ok(None);
    }
    Ok(Some(ArmingRefusal {
        issue: Some(lane.issue),
        action: provenance_refusal_action(mode),
        reason: format!(
            "PR #{} is not positively linked to local lane {} for issue #{}; pass --pr {} --confirm-unlinked to override",
            pull.number, lane.attempt_id, lane.issue, pull.number
        ),
        uncorroborated: true,
    }))
}
