use std::fs;
use std::io::Read;
use std::path::PathBuf;

use clap::{ArgGroup, Args};
use foreman_contract::goal::{Goal, GoalInput, GoalSelectors, goal_from_selectors, validate_goal};
use foreman_ipc::cli::CliError;
use serde_json::Value;

const MAX_GOAL_FILE_BYTES: u64 = 128 * 1024;

#[derive(Debug, Default, Args)]
#[command(group(ArgGroup::new("goal_selectors")
    .args(["goal_types", "goal_priorities", "goal_labels", "goal_exclude_labels", "goal_milestones", "goal_issues", "goal_under"])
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
    /// Read a version 1 goal JSON object (`{"version": 1, "select": …}`) from this file;
    /// exclusive with the selector flags.
    #[arg(long = "goal", value_name = "PATH")]
    goal_file: Option<PathBuf>,
}

impl GoalFlags {
    pub(crate) fn resolve(self) -> Result<Option<GoalInput>, CliError> {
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

    pub(crate) fn into_wire(self) -> Result<Option<Value>, CliError> {
        self.resolve()?
            .map(|input| goal_wire(input.goal))
            .transpose()
    }
}

pub(crate) fn goal_wire(goal: Goal) -> Result<Value, CliError> {
    serde_json::to_value(goal).map_err(|e| CliError::runtime(format!("failed to encode goal: {e}")))
}
