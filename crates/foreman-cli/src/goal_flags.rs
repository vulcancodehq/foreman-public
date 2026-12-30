use std::fs;
use std::io::Read;
use std::path::PathBuf;

use clap::{ArgGroup, Args};
use foreman_contract::goal::{Goal, GoalInput, GoalSelectors, goal_from_selectors, validate_goal};
use foreman_contract::planner::state::DerivedState;
use foreman_ipc::cli::CliError;
use foreman_protocol::{RepoStateParams, RepoStateResult};
use serde::Serialize;
use serde_json::{Value, json};

use crate::{RpcOptions, parse_issue_selector};

const MAX_GOAL_FILE_BYTES: u64 = 128 * 1024;

#[derive(Debug, Default, Args)]
#[command(group(ArgGroup::new("goal_selectors")
    .args(["goal_types", "goal_priorities", "goal_labels", "goal_exclude_labels", "goal_milestones", "goal_issues", "goal_under", "goal_targets"])
    .multiple(true)
    .conflicts_with("goal_file")))]
pub(crate) struct GoalFlags {
    /// Select issues with this exact native issue type (repeatable).
    #[arg(long = "type", value_name = "TYPE")]
    goal_types: Vec<String>,
    /// Select issues with this priority, `p0` to `p3` (repeatable).
    #[arg(long = "priority", value_name = "PRIORITY")]
    goal_priorities: Vec<String>,
    /// Select issues with this label, case-insensitive (repeatable).
    #[arg(long = "label", value_name = "LABEL")]
    goal_labels: Vec<String>,
    /// Exclude issues with this label, case-insensitive (repeatable).
    #[arg(long = "exclude-label", value_name = "LABEL")]
    goal_exclude_labels: Vec<String>,
    /// Select issues in the milestone with this exact title (repeatable).
    #[arg(long = "milestone", value_name = "TITLE")]
    goal_milestones: Vec<String>,
    /// Select this issue itself (repeatable).
    #[arg(long = "issue", value_name = "ISSUE")]
    goal_issues: Vec<u64>,
    /// Select the recursive sub-issue descendants of this issue (repeatable).
    #[arg(long = "under", value_name = "ISSUE")]
    goal_under: Vec<u64>,
    /// Select issue `<N>` or `#<N>` as `--under` when it is an Epic or parent, and as `--issue`
    /// otherwise (repeatable).
    #[arg(
        long = "target",
        value_name = "ISSUE",
        value_parser = parse_issue_selector,
        conflicts_with_all = ["goal_issues", "goal_under"]
    )]
    goal_targets: Vec<u64>,
    /// Read a version 1 goal JSON object (`{"version": 1, "select": …}`) from this file;
    /// exclusive with the selector flags.
    #[arg(long = "goal", value_name = "PATH")]
    goal_file: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "lowercase")]
enum TargetSelector {
    Under,
    Issue,
}

#[derive(Debug, Serialize)]
pub(crate) struct ResolvedTarget {
    number: u64,
    selector: TargetSelector,
}

impl ResolvedTarget {
    fn expression(&self) -> Value {
        match self.selector {
            TargetSelector::Under => json!({ "under": self.number }),
            TargetSelector::Issue => json!({ "issue": self.number }),
        }
    }
}

pub(crate) struct TargetState {
    pub(crate) number: u64,
    pub(crate) state: DerivedState,
    pub(crate) reasons: Vec<String>,
}

pub(crate) struct ResolvedGoal {
    pub(crate) goal: Option<GoalInput>,
    pub(crate) targets: Vec<ResolvedTarget>,
}

impl ResolvedGoal {
    pub(crate) fn into_wire(self) -> Result<Option<Value>, CliError> {
        self.goal.map(|input| goal_wire(input.goal)).transpose()
    }
}

impl GoalFlags {
    pub(crate) fn with_target(mut self, target: Option<u64>) -> Self {
        self.goal_targets.extend(target);
        self
    }

    pub(crate) fn has_targets(&self) -> bool {
        !self.goal_targets.is_empty()
    }

    pub(crate) fn resolve_online(
        self,
        rpc: RpcOptions<'_>,
        repo: &str,
        today: Option<&str>,
    ) -> Result<ResolvedGoal, CliError> {
        self.resolve(repo, || {
            let params = RepoStateParams {
                repo: repo.to_owned(),
                today: today.map(str::to_owned),
                config_yaml: None,
            };
            let state: RepoStateResult =
                serde_json::from_value(rpc.call_unary("repo.state", &params)?)
                    .map_err(|e| CliError::runtime(format!("invalid repo.state response: {e}")))?;
            Ok(state
                .issues
                .into_iter()
                .map(|row| TargetState {
                    number: row.number,
                    state: row.state,
                    reasons: row.reasons,
                })
                .collect())
        })
    }

    /// Calls `states` only when there are targets to resolve.
    pub(crate) fn resolve(
        mut self,
        repo: &str,
        states: impl FnOnce() -> Result<Vec<TargetState>, CliError>,
    ) -> Result<ResolvedGoal, CliError> {
        let numbers = std::mem::take(&mut self.goal_targets);
        let goal = self.explicit_goal()?;
        if numbers.is_empty() {
            return Ok(ResolvedGoal {
                goal,
                targets: Vec::new(),
            });
        }
        let targets = resolve_targets(&numbers, repo, &states()?)?;
        let any: Vec<Value> = targets.iter().map(ResolvedTarget::expression).collect();
        let mut dimensions = vec![json!({ "any": any })];
        if let Some(input) = goal {
            dimensions.push(json!(input.goal.select));
        }
        let goal = validate_goal(&json!({ "version": 1, "select": { "all": dimensions } }))
            .map_err(|e| CliError::usage(e.to_string()))?;
        Ok(ResolvedGoal {
            goal: Some(GoalInput { goal }),
            targets,
        })
    }

    fn explicit_goal(self) -> Result<Option<GoalInput>, CliError> {
        let selectors = GoalSelectors {
            types: self.goal_types,
            priorities: self.goal_priorities,
            labels: self.goal_labels,
            exclude_labels: self.goal_exclude_labels,
            milestones: self.goal_milestones,
            issues: self.goal_issues,
            under: self.goal_under,
        };
        let Some(path) = self.goal_file else {
            return goal_from_selectors(&selectors).map_err(|e| CliError::usage(e.to_string()));
        };
        let invalid = |reason: String| CliError::usage(format!("invalid goal: {reason}"));
        let mut text = String::new();
        fs::File::open(&path)
            .and_then(|file| file.take(MAX_GOAL_FILE_BYTES + 1).read_to_string(&mut text))
            .map_err(|e| invalid(format!("cannot read {}: {e}", path.display())))?;
        if text.len() as u64 > MAX_GOAL_FILE_BYTES {
            return Err(invalid("file exceeds 128 KiB".to_owned()));
        }
        let value: Value = serde_json::from_str(&text)
            .map_err(|e| invalid(format!("{} is not JSON: {e}", path.display())))?;
        let goal = validate_goal(&value).map_err(|e| CliError::usage(e.to_string()))?;
        Ok(Some(GoalInput { goal }))
    }
}

fn resolve_targets(
    numbers: &[u64],
    repo: &str,
    states: &[TargetState],
) -> Result<Vec<ResolvedTarget>, CliError> {
    let mut targets: Vec<ResolvedTarget> = Vec::new();
    for &number in numbers {
        if targets.iter().any(|target| target.number == number) {
            continue;
        }
        let unresolved = |problem: String| {
            CliError::usage(format!(
                "#{number} {problem}; pass --under {number} or --issue {number} explicitly"
            ))
        };
        let row = states
            .iter()
            .find(|row| row.number == number)
            .ok_or_else(|| unresolved(format!("is not an open work issue in {repo}")))?;
        let selector = match row.state {
            DerivedState::Container => TargetSelector::Under,
            DerivedState::Invalid => {
                return Err(unresolved(format!(
                    "fails lint ({}), so its kind is unknown",
                    row.reasons.join(", ")
                )));
            }
            _ => TargetSelector::Issue,
        };
        targets.push(ResolvedTarget { number, selector });
    }
    Ok(targets)
}

pub(crate) fn goal_wire(goal: Goal) -> Result<Value, CliError> {
    serde_json::to_value(goal).map_err(|e| CliError::runtime(format!("failed to encode goal: {e}")))
}
