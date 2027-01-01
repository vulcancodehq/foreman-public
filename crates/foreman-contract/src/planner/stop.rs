//! Recovery stop and eligibility calculation for open p0 Bugs.

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::config::ForemanConfig;
use crate::goal::{ScopeInclusion, prerequisite_closure};
use crate::health::BoundIncident;
use crate::snapshot::{Issue, IssueState, Snapshot, is_local_blocker};

/// Recovery stop status and eligible repair work.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryEligibility {
    pub stopped: bool,
    pub stops: Vec<Issue>,
    pub incidents: Vec<BoundIncident>,
    pub associated: bool,
    pub eligible: Vec<ScopeInclusion>,
    pub excluded: Vec<ScopeInclusion>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outside_goal: Option<Vec<ScopeInclusion>>,
}

/// Computes ordinary-admission stop state and eligible recovery issues. The `exempt` issues, from
/// [`ForemanConfig::exempt_issues`], never stop admission.
pub fn recovery_eligibility(
    snapshot: &Snapshot,
    config: &ForemanConfig,
    exempt: &HashSet<u64>,
) -> RecoveryEligibility {
    let mut stops: Vec<Issue> = snapshot
        .issues
        .iter()
        .filter(|issue| {
            issue
                .issue_type
                .as_deref()
                .is_some_and(|t| t.eq_ignore_ascii_case("bug"))
                && issue.has_label("priority: p0")
                && !issue.has_label("foreman: hold")
                && !exempt.contains(&issue.number)
        })
        .cloned()
        .collect();
    stops.sort_by_key(|i| i.number);

    if stops.is_empty() {
        return RecoveryEligibility {
            stopped: false,
            stops,
            incidents: Vec::new(),
            associated: true,
            eligible: Vec::new(),
            excluded: Vec::new(),
            outside_goal: None,
        };
    }

    let mut seeds = recovery_seeds(snapshot, &stops);
    seeds.retain(|number, _| !exempt.contains(number));
    let (eligible, excluded) =
        recovery_prerequisites(snapshot, seeds, config, exempt).unwrap_or_default();

    RecoveryEligibility {
        stopped: true,
        stops,
        incidents: Vec::new(),
        associated: true,
        eligible,
        excluded,
        outside_goal: None,
    }
}

fn recovery_seeds(snapshot: &Snapshot, stops: &[Issue]) -> BTreeMap<u64, ScopeInclusion> {
    let stopping: HashSet<u64> = stops.iter().map(|i| i.number).collect();
    let mut seeds: BTreeMap<u64, ScopeInclusion> = BTreeMap::new();
    let mut sorted_issues: Vec<&Issue> = snapshot.issues.iter().collect();
    sorted_issues.sort_by_key(|i| i.number);

    for issue in &sorted_issues {
        let reason = if issue.has_label("priority: p0") {
            Some("p0 issue".to_owned())
        } else if let Some(parent) = issue.parent
            && stopping.contains(&parent)
        {
            Some(format!("sub-issue of #{parent}"))
        } else {
            None
        };
        if let Some(r) = reason {
            seeds.insert(
                issue.number,
                ScopeInclusion {
                    issue: issue.number,
                    reason: r,
                    path: vec![issue.number],
                },
            );
        }
    }

    for stop in stops {
        for blocker in &stop.blocked_by {
            if blocker.state == IssueState::Open
                && is_local_blocker(blocker, &snapshot.repo)
                && snapshot.issues.iter().any(|i| i.number == blocker.number)
                && !seeds.contains_key(&blocker.number)
            {
                seeds.insert(
                    blocker.number,
                    ScopeInclusion {
                        issue: blocker.number,
                        reason: format!("blocks #{}", stop.number),
                        path: vec![stop.number, blocker.number],
                    },
                );
            }
        }
    }
    seeds
}

fn recovery_prerequisites(
    snapshot: &Snapshot,
    seeds: BTreeMap<u64, ScopeInclusion>,
    config: &ForemanConfig,
    exempt: &HashSet<u64>,
) -> Result<(Vec<ScopeInclusion>, Vec<ScopeInclusion>), crate::goal::GoalError> {
    let seed_paths: Vec<Vec<u64>> = seeds.values().map(|s| s.path.clone()).collect();
    let seed_keys: HashSet<u64> = seeds.keys().copied().collect();

    let closure = prerequisite_closure(
        snapshot,
        seed_paths,
        &seed_keys,
        |issue| {
            exempt
                .contains(&issue.number)
                .then(|| config.exempt_role(issue.number).to_owned())
        },
        |_| Ok(()),
    )?;

    let excluded_nums: HashSet<u64> = closure.excluded.iter().map(|e| e.issue).collect();
    let mut eligible: Vec<ScopeInclusion> = seeds
        .into_values()
        .chain(closure.prerequisites)
        .filter(|item| !excluded_nums.contains(&item.issue))
        .collect();
    eligible.sort_by_key(|item| item.issue);
    Ok((eligible, closure.excluded))
}

/// Formats the human-readable admission-stop reason string.
pub fn recovery_stop_reason(recovery: &RecoveryEligibility) -> String {
    let stops: Vec<String> = recovery
        .stops
        .iter()
        .map(|issue| format!("#{}", issue.number))
        .collect();
    format!("admission stopped by {}", stops.join(", "))
}
