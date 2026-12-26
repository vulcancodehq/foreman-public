use serde::{Deserialize, Serialize};

pub const MAX_GH_STDIN_BYTES: usize = 1024 * 1024;
pub const MAX_GH_OUTPUT_BYTES: usize = 2 * 1024 * 1024;
pub const GH_EXEC_TIMEOUT_SECS: u64 = 60;

/// Founder-only operation that answers with the running relay's [`RelayPolicy`].
pub const RELAY_POLICY_OP: &str = "relay.policy";
/// Changes whenever `pr_only` starts to promise something else.
pub const RELAY_POLICY_VERSION: u32 = 1;

/// What the running relay enforces for every lane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub struct RelayPolicy {
    pub policy_version: u32,
    /// The relay refuses every request that merges a pull request or arms auto-merge.
    pub pr_only: bool,
}

impl RelayPolicy {
    pub const fn new(pr_only: bool) -> Self {
        Self {
            policy_version: RELAY_POLICY_VERSION,
            pr_only,
        }
    }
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
