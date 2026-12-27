use super::edit::has_spec_label;
use super::snapshot::{
    adoption_command, declared_not_before, draft_path_for, issue_refusal,
    load_snapshot_and_running, resolve_today, trusted_design, validate_positive_list,
};
use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};
use crate::snapshot_builder::parse_goal_param;
use crate::tracker_ops::{invalid, norm_repo};
use foreman_contract::body::{parse_holds, verification_marker};
use foreman_contract::config::ForemanConfig;
use foreman_contract::goal::{outside_goal, resolve_goal};
use foreman_contract::lint::{RuleId, Severity, lint_snapshot};
use foreman_contract::planner::state::{design_for, lane_spec, stale_reasons};
use foreman_contract::planner::{Plan, PlanInputs, plan_with_states};
use foreman_contract::snapshot::{Issue, Snapshot, open_blocker_names};
use foreman_contract::vocab::reserved_family;
use foreman_protocol::{RefineDisposition, RefineNextEntry, RefineNextParams, RefineNextResult};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

fn is_repairable_adoption_rule(rule: RuleId) -> bool {
    matches!(
        rule,
        RuleId::DesignIssueUnblocking
            | RuleId::LaneSpecMissing
            | RuleId::SpecStateMissing
            | RuleId::ForemanBlockInvalid
            | RuleId::TypeMissing
            | RuleId::LabelConflict
    )
}

fn adoption_repairs(
    snapshot: &Snapshot,
    plan: &Plan,
    running: &HashSet<u64>,
    config: Option<&ForemanConfig>,
    findings: &[foreman_contract::lint::Finding],
) -> Vec<u64> {
    if plan.paused {
        return Vec::new();
    }
    if plan.scope.is_some()
        && findings
            .iter()
            .any(|f| f.severity == Severity::Error && !f.subject.starts_with('#'))
    {
        return Vec::new();
    }
    let planned: HashSet<u64> = plan.refinement.candidates.iter().copied().collect();
    let open: HashSet<u64> = snapshot.issues.iter().map(|i| i.number).collect();
    let control_issue = config.and_then(|c| c.control_issue);

    let mut out: Vec<u64> = snapshot
        .issues
        .iter()
        .filter(|issue| {
            let Some(product) = design_for(&issue.body) else {
                return false;
            };
            if planned.contains(&issue.number)
                || Some(issue.number) == control_issue
                || !open.contains(&product)
                || (trusted_design(issue) && lane_spec(issue).is_some())
            {
                return false;
            }
            if let Some(ref scope) = plan.scope
                && outside_goal(scope, issue.number).is_some()
            {
                return false;
            }
            if !plan.recovery.incidents.is_empty()
                && !plan
                    .recovery
                    .eligible
                    .iter()
                    .any(|e| e.issue == issue.number)
            {
                return false;
            }
            let subj = format!("#{}", issue.number);
            if findings.iter().any(|f| {
                f.subject == subj
                    && f.severity == Severity::Error
                    && !is_repairable_adoption_rule(f.rule)
            }) {
                return false;
            }
            adoption_issue_available(issue, snapshot, running, config, plan)
                && parse_holds(&issue.body)
                    .iter()
                    .all(|hold| !open.contains(&hold.until))
        })
        .map(|i| i.number)
        .collect();
    out.sort_unstable();
    out
}

fn adoption_issue_available(
    issue: &Issue,
    snapshot: &Snapshot,
    running: &HashSet<u64>,
    config: Option<&ForemanConfig>,
    plan: &Plan,
) -> bool {
    issue
        .labels
        .iter()
        .filter(|label| reserved_family(label) == Some("priority"))
        .count()
        <= 1
        && verification_marker(&issue.body).is_none()
        && issue_refusal(Some(issue), running, snapshot, config, false).is_empty()
        && !has_spec_label(&issue.labels, "foreman: hold")
        && open_blocker_names(&issue.blocked_by, &snapshot.repo).is_empty()
        && declared_not_before(&issue.body).is_none_or(|date| date <= plan.today)
}

/// Selects the next refinement candidates for a coordinator wake (`refine.next`).
pub async fn handle_refine_next(
    core: &Arc<DaemonCore>,
    p: RefineNextParams,
) -> ForemandResult<RefineNextResult> {
    let repo = norm_repo(&p.repo)?;
    let wake = WakeState::parse(&p)?;
    let goal = parse_goal_param(p.goal.as_ref())?;
    let today = resolve_today(core, p.today.as_deref())?;
    let (_repo_rec, cfg, snapshot, running) = load_snapshot_and_running(core, &repo).await?;
    let policy = core.label_exclusion_policy(&repo, goal.as_ref());
    let excluded_issues = policy.excluded_numbers(
        snapshot
            .issues
            .iter()
            .map(|i| (i.number, i.labels.as_slice())),
    );
    let excluded_labels = policy.into_labels();
    let scope = goal
        .as_ref()
        .map(|goal| resolve_goal(&snapshot, goal).map_err(|e| ForemandError::Plan(e.to_string())))
        .transpose()?;

    let mut inputs = PlanInputs::new(today);
    inputs.running = running.clone();
    inputs.scope = scope;
    inputs.exclude_issues = excluded_issues.clone();
    let (plan, states) =
        plan_with_states(&snapshot, &inputs).map_err(|e| ForemandError::Plan(e.to_string()))?;
    let lint_report = lint_snapshot(&snapshot, None);
    let issues: HashMap<_, _> = snapshot.issues.iter().map(|i| (i.number, i)).collect();
    let states: HashMap<_, _> = states.iter().map(|s| (s.number, s)).collect();
    let repairs = adoption_repairs(
        &snapshot,
        &plan,
        &running,
        cfg.as_ref(),
        &lint_report.findings,
    );
    let candidates = collect_next_candidates(
        repairs,
        &plan.refinement.candidates,
        &excluded_issues,
        &issues,
    );
    let count = p.count.unwrap_or(plan.refinement.count as i64);
    let mut reason = wake.stop_reason(&plan, count, &running, &issues);
    let slots = if reason.is_none() {
        wake.slots(count, p.limit)
    } else {
        0
    };
    let next: Vec<_> = candidates
        .iter()
        .filter(|number| !wake.tried.contains(number) && !wake.in_progress.contains(number))
        .filter_map(|number| issues.get(number))
        .filter(|issue| design_for(&issue.body).is_none_or(|product| issues.contains_key(&product)))
        .take(slots)
        .map(|issue| {
            next_entry(
                core,
                &snapshot,
                cfg.as_ref(),
                issue,
                states.get(&issue.number).copied(),
            )
        })
        .collect();
    if next.is_empty() && reason.is_none() {
        reason = Some(if wake.in_progress.is_empty() {
            "no untried candidate"
        } else {
            "drafts in progress"
        });
    }
    Ok(RefineNextResult {
        repo,
        count,
        candidates,
        complete: next.is_empty() && wake.in_progress.is_empty(),
        next,
        reason: reason.map(str::to_owned),
        excluded_labels,
    })
}

fn collect_next_candidates(
    repairs: Vec<u64>,
    planned: &[u64],
    excluded_issues: &HashSet<u64>,
    issues: &HashMap<u64, &Issue>,
) -> Vec<u64> {
    repairs
        .into_iter()
        .filter(|number| !excluded_issues.contains(number))
        .chain(planned.iter().copied())
        .filter(|n| {
            issues
                .get(n)
                .is_none_or(|issue| verification_marker(&issue.body).is_none())
        })
        .collect()
}

struct WakeState {
    tried: HashSet<u64>,
    written: HashSet<u64>,
    in_progress: HashSet<u64>,
}

impl WakeState {
    fn parse(p: &RefineNextParams) -> ForemandResult<Self> {
        validate_positive_list(&p.tried, "tried")?;
        validate_positive_list(&p.written, "written")?;
        validate_positive_list(&p.in_progress, "in_progress")?;
        let wake = Self {
            tried: p.tried.iter().copied().collect(),
            written: p.written.iter().copied().collect(),
            in_progress: p.in_progress.iter().copied().collect(),
        };
        if (p.count.is_none() && (!wake.tried.is_empty() || !wake.in_progress.is_empty()))
            || wake
                .written
                .iter()
                .any(|n| !wake.tried.contains(n) || wake.in_progress.contains(n))
        {
            return Err(invalid(
                "count is required after a wake starts; written must be tried and finished",
            ));
        }
        Ok(wake)
    }

    fn slots(&self, count: i64, limit: Option<usize>) -> usize {
        let slots = if count <= 0 {
            usize::from(self.in_progress.is_empty())
        } else {
            (count as usize).saturating_sub(self.in_progress.len())
        };
        slots.min(limit.unwrap_or(usize::MAX))
    }

    fn stop_reason(
        &self,
        plan: &Plan,
        count: i64,
        running: &HashSet<u64>,
        issues: &HashMap<u64, &Issue>,
    ) -> Option<&'static str> {
        if plan.paused {
            Some("paused")
        } else if !self.written.is_empty() && (count <= 0 || self.in_progress.is_empty()) {
            Some("a tracker write ended the wake")
        } else if !running.is_empty()
            && self.tried.iter().any(|n| {
                self.written.contains(n)
                    || issues.get(n).is_none_or(|issue| {
                        design_for(&issue.body).is_none()
                            || (trusted_design(issue) && lane_spec(issue).is_some())
                    })
            })
        {
            Some("a lane running")
        } else {
            None
        }
    }
}

fn next_entry(
    core: &DaemonCore,
    snapshot: &Snapshot,
    cfg: Option<&ForemanConfig>,
    issue: &Issue,
    derived: Option<&foreman_contract::DerivedIssueState>,
) -> RefineNextEntry {
    let lane = lane_spec(issue);
    let stale = stale_reasons(snapshot, issue, cfg);
    let product = design_for(&issue.body);
    let is_draft = has_spec_label(&issue.labels, "spec: draft");
    let (disposition, draft_path, command) = if let Some(product) = product
        && (!trusted_design(issue) || lane.is_none())
    {
        (
            RefineDisposition::Adopt,
            None,
            Some(adoption_command(&snapshot.repo, product, issue.number)),
        )
    } else {
        let disposition = if product.is_none() && (is_draft || lane.is_none() || !stale.is_empty())
        {
            RefineDisposition::Redraft
        } else {
            RefineDisposition::Refresh
        };
        (
            disposition,
            Some(draft_path_for(core, &snapshot.repo, issue.number)),
            None,
        )
    };
    let mut seen = HashSet::new();
    let reasons = derived
        .into_iter()
        .flat_map(|s| s.reasons.iter().cloned())
        .chain(stale)
        .chain(is_draft.then(|| "spec: draft".to_owned()))
        .chain(lane.is_none().then(|| "no valid lane".to_owned()))
        .filter(|reason| seen.insert(reason.clone()))
        .collect();
    RefineNextEntry {
        issue: issue.number,
        disposition,
        reasons,
        draft_path,
        command,
    }
}
