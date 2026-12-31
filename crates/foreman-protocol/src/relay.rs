use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::WorkflowTier;

pub const MAX_GH_STDIN_BYTES: usize = 1024 * 1024;
pub const MAX_GH_OUTPUT_BYTES: usize = 2 * 1024 * 1024;
pub const GH_EXEC_TIMEOUT_SECS: u64 = 60;

/// Founder-only operation that answers with the running relay's [`RelayPolicy`].
pub const RELAY_POLICY_OP: &str = "relay.policy";
/// Changes whenever `pr_only` starts to promise something else.
pub const RELAY_POLICY_VERSION: u32 = 1;

/// Lane operation that commits granted workflow files to the lane's issue branch.
pub const RELAY_WORKFLOW_COMMIT_OP: &str = "relay.workflow_commit";
/// The request passed every check, but its branch does not exist yet.
pub const ERR_BRANCH_NOT_FOUND: &str = "branch_not_found";
pub const MAX_COMMIT_MESSAGE_BYTES: usize = 64 * 1024;

/// What the running relay enforces for every lane.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct RelayPolicy {
    pub policy_version: u32,
    /// The relay refuses every request that merges a pull request or arms auto-merge.
    pub pr_only: bool,
    /// Workflow publication policy by repository. Empty when publication is disabled.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub workflows: BTreeMap<String, RelayWorkflowRepoPolicy>,
}

/// Workflow paths that the host allows or denies in one repository.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct RelayWorkflowRepoPolicy {
    pub allow_tier1: Vec<String>,
    pub allow_tier2: Vec<String>,
    pub deny: Vec<String>,
}

impl RelayPolicy {
    pub const fn new(pr_only: bool) -> Self {
        Self {
            policy_version: RELAY_POLICY_VERSION,
            pr_only,
            workflows: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RelayWorkflowCommitAddition {
    pub path: String,
    pub contents_b64: String,
}

/// Has no `Debug` because `capability` is a secret.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RelayWorkflowCommitParams {
    pub capability: String,
    pub repo: String,
    pub issue: u64,
    pub attempt_id: Uuid,
    pub branch: String,
    pub expected_head_oid: String,
    pub message: String,
    pub additions: Vec<RelayWorkflowCommitAddition>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RelayWorkflowCommitResult {
    pub oid: String,
    pub url: Option<String>,
    pub tier: WorkflowTier,
}

/// Splits a commit message into its headline and optional body. Returns `None` for a message that
/// is too long, contains NUL or has no headline.
pub fn split_commit_message(message: &str) -> Option<(&str, Option<&str>)> {
    if message.len() > MAX_COMMIT_MESSAGE_BYTES || message.contains('\0') {
        return None;
    }
    let (headline, body) = message.split_once('\n').unwrap_or((message, ""));
    let headline = headline.trim();
    let body = body.trim_start_matches(['\r', '\n']);
    (!headline.is_empty()).then_some((headline, (!body.is_empty()).then_some(body)))
}

#[derive(Deserialize, Serialize)]
pub struct RelayGhResult {
    pub exit_code: i32,
    pub stdout_b64: String,
    pub stderr_b64: String,
}

pub fn gh_value_flag(flag: &str) -> bool {
    matches!(
        flag,
        "--repo"
            | "-R"
            | "--json"
            | "--jq"
            | "-q"
            | "--template"
            | "-t"
            | "--input"
            | "--body-file"
            | "--field"
            | "-F"
            | "--raw-field"
            | "-f"
            | "--header"
            | "-H"
            | "--method"
            | "-X"
            | "--preview"
            | "-p"
            | "--title"
            | "--body"
            | "--base"
            | "--head"
            | "--label"
            | "--milestone"
            | "--assignee"
            | "--reviewer"
            | "--state"
            | "--search"
            | "--limit"
            | "-L"
            | "--author"
            | "--match-head-commit"
            | "--subject"
            | "--job"
            | "--branch"
            | "--add-label"
            | "--remove-label"
            | "--add-assignee"
            | "--remove-assignee"
    )
}

/// Splits the equal-sign and attached shorthand forms that GitHub CLI accepts for value flags.
pub fn split_gh_flag(arg: &str) -> (&str, Option<&str>) {
    if arg.starts_with('-')
        && let Some(short) = arg.get(..2)
        && gh_value_flag(short)
        && let Some(rest) = arg.get(2..).filter(|rest| !rest.is_empty())
    {
        return (short, Some(rest.strip_prefix('=').unwrap_or(rest)));
    }
    arg.split_once('=')
        .map_or((arg, None), |(flag, value)| (flag, Some(value)))
}
