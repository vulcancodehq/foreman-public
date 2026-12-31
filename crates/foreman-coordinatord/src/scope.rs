//! The immutable goal of this daemon. Every issue is matched against it here before any action,
//! whatever `foremand` planned.

use std::collections::BTreeSet;
use std::path::Path;

use foreman_contract::config::MergeMethod;
use foreman_contract::goal::{
    ClosedGoalSelection, Expression, GoalInput, expression_leaves, validate_goal,
};
use foreman_contract::snapshot::{Issue, Milestone, RepoSettings, Snapshot};
use serde::Deserialize;
use serde_json::{Value, json};
use url::Url;

use crate::config::{read_private, require_http};
use crate::error::{CoordError, CoordResult};

const DEFAULT_CASE_TITLE_PREFIX: &str = "Performance regression: ";
const MAX_CASE_TITLE_PREFIX: usize = 128;
const MAX_CASE_ID: usize = 64;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GoalFile {
    version: u64,
    select: Value,
    #[serde(default)]
    allowed_issues: Option<BTreeSet<u64>>,
    case_ids: BTreeSet<String>,
    #[serde(default)]
    case_title_prefix: Option<String>,
    #[serde(default)]
    admission_check_url: Option<String>,
}

/// Identifier of a monitored case: lowercase ASCII letters, digits, `_`, `:` and `-`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct CaseId(String);

impl CaseId {
    pub fn parse(raw: &str) -> Option<Self> {
        let valid = (1..=MAX_CASE_ID).contains(&raw.len())
            && raw
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_:-".contains(&b));
        valid.then(|| Self(raw.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn of_title(title: &str, prefix: &str) -> Option<Self> {
        Self::parse(title.strip_prefix(prefix)?.trim())
    }
}

fn is_title_prefix(prefix: &str) -> bool {
    prefix.len() <= MAX_CASE_TITLE_PREFIX
        && !prefix.trim().is_empty()
        && prefix.bytes().all(|b| matches!(b, b' '..=b'~'))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutOfScope {
    NotSelected,
    NotAllowed,
    UnknownCase,
}

#[derive(Debug)]
pub struct GoalPolicy {
    input: GoalInput,
    allowed_issues: Option<BTreeSet<u64>>,
    case_ids: BTreeSet<CaseId>,
    case_title_prefix: String,
    pub admission_check: Option<Url>,
}

impl GoalPolicy {
    pub fn load(path: &Path) -> CoordResult<Self> {
        Self::from_json(&read_private(path)?)
    }

    pub fn from_json(bytes: &[u8]) -> CoordResult<Self> {
        let refuse = |reason: String| CoordError::Config(format!("goal: {reason}"));
        let file: GoalFile =
            serde_json::from_slice(bytes).map_err(|error| refuse(error.to_string()))?;
        if !file.select["all"].is_array() {
            return Err(refuse("select must be an `all` of selectors".into()));
        }
        let goal = validate_goal(&json!({ "version": file.version, "select": file.select }))
            .map_err(|error| refuse(error.to_string()))?;
        if expression_leaves(&goal.select)
            .iter()
            .any(|leaf| matches!(leaf, Expression::Under(_)))
        {
            return Err(refuse(
                "`under` depends on the tracker and is not immutable".into(),
            ));
        }
        let case_ids = file
            .case_ids
            .iter()
            .map(|id| CaseId::parse(id).ok_or_else(|| refuse(format!("bad case ID {id:?}"))))
            .collect::<Result<BTreeSet<_>, _>>()?;
        if case_ids.is_empty() {
            return Err(refuse("case_ids must name at least one case".into()));
        }
        let case_title_prefix = file
            .case_title_prefix
            .unwrap_or_else(|| DEFAULT_CASE_TITLE_PREFIX.to_owned());
        if !is_title_prefix(&case_title_prefix) {
            return Err(refuse(format!(
                "case_title_prefix must be 1 to {MAX_CASE_TITLE_PREFIX} printable ASCII characters and not blank"
            )));
        }
        let admission_check = file
            .admission_check_url
            .as_deref()
            .map(require_http)
            .transpose()?;
        let has_trial = file
            .allowed_issues
            .as_ref()
            .is_some_and(|all| !all.is_empty());
        if !has_trial && admission_check.is_none() {
            return Err(refuse(
                "either allowed_issues or admission_check_url must confirm an issue".into(),
            ));
        }
        let policy = Self {
            input: GoalInput { goal },
            allowed_issues: file.allowed_issues,
            case_ids,
            case_title_prefix,
            admission_check,
        };
        if !policy.is_bounded() {
            return Err(refuse("select needs a positive selector".into()));
        }
        Ok(policy)
    }

    /// A goal that admits no issue, for work that needs none.
    pub fn closed() -> CoordResult<Self> {
        let mut policy = Self::from_json(
            br#"{"version":1,"select":{"all":[{"type":"Bug"}]},"case_ids":["none"],"allowed_issues":[0]}"#,
        )?;
        policy.case_ids.clear();
        Ok(policy)
    }

    fn is_bounded(&self) -> bool {
        matches!(
            ClosedGoalSelection::resolve(&self.vocabulary(None), &self.input),
            Ok(Some(_)) | Err(_)
        )
    }

    /// The goal as `foremand` takes it.
    pub fn wire(&self) -> Value {
        json!(self.input.goal)
    }

    /// Returns the recognized case that `issue` reports.
    pub fn admit(&self, issue: &Issue) -> Result<CaseId, OutOfScope> {
        let snapshot = self.vocabulary(Some(issue));
        let selected = ClosedGoalSelection::resolve(&snapshot, &self.input)
            .ok()
            .flatten()
            .is_some_and(|selection| selection.matches(issue));
        if !selected {
            return Err(OutOfScope::NotSelected);
        }
        if self
            .allowed_issues
            .as_ref()
            .is_some_and(|allowed| !allowed.contains(&issue.number))
        {
            return Err(OutOfScope::NotAllowed);
        }
        CaseId::of_title(&issue.title, &self.case_title_prefix)
            .filter(|case| self.case_ids.contains(case))
            .ok_or(OutOfScope::UnknownCase)
    }

    fn vocabulary(&self, issue: Option<&Issue>) -> Snapshot {
        let mut snapshot = Snapshot {
            format_version: 1,
            repo: String::new(),
            fetched_at: String::new(),
            default_branch: String::new(),
            default_branch_sha: None,
            main_commits: None,
            base_comparisons: None,
            visual_evidence: None,
            settings: RepoSettings {
                auto_merge_allowed: false,
                merge_methods_allowed: Vec::<MergeMethod>::new(),
            },
            required_checks: Vec::new(),
            issue_types: Vec::new(),
            labels: Vec::new(),
            milestones: Vec::<Milestone>::new(),
            pinned_issues: Vec::new(),
            config: None,
            issues: issue.cloned().into_iter().collect(),
            goal_issues: None,
            pull_requests: Vec::new(),
        };
        for leaf in expression_leaves(&self.input.goal.select) {
            match leaf {
                Expression::Type(name) => snapshot.issue_types.push(name.clone()),
                Expression::Label(name) => snapshot.labels.push(name.clone()),
                Expression::Priority(level) => snapshot.labels.push(format!("priority: {level}")),
                _ => {}
            }
        }
        snapshot
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn goal(prefix: Option<&str>) -> CoordResult<GoalPolicy> {
        let mut goal = json!({
            "version": 1, "select": {"all": [{"type": "Bug"}]}, "allowed_issues": [1],
            "case_ids": ["linux:linux-upgrade-doctor"],
        });
        if let Some(prefix) = prefix {
            goal["case_title_prefix"] = json!(prefix);
        }
        GoalPolicy::from_json(goal.to_string().as_bytes())
    }

    #[test]
    fn a_goal_admits_only_titles_with_its_prefix() {
        for (prefix, admitted, refused) in [
            (None, "Performance regression: ", "E2E failure: "),
            (
                Some("E2E failure: "),
                "E2E failure: ",
                "Performance regression: ",
            ),
        ] {
            let policy = goal(prefix).unwrap();
            let admit = |prefix: &str| {
                let title = format!("{prefix}linux:linux-upgrade-doctor");
                CaseId::of_title(&title, &policy.case_title_prefix)
            };
            assert_eq!(admit(admitted).as_ref(), policy.case_ids.first());
            assert_eq!(admit(refused), None);
        }
    }

    #[test]
    fn a_title_prefix_is_bounded_printable_ascii() {
        let longest = "x".repeat(128);
        assert!(goal(Some(&longest)).is_ok());
        let too_long = "x".repeat(129);
        for prefix in [
            "",
            "  ",
            &too_long,
            "E2E\n",
            "E2E\r",
            "E2E\t",
            "E2E\u{7f}",
            "é: ",
        ] {
            assert!(goal(Some(prefix)).is_err(), "{prefix:?}");
        }
        let unknown = br#"{"version":1,"select":{"all":[{"type":"Bug"}]},"case_ids":["a"],"allowed_issues":[1],"title_prefix":"x"}"#;
        assert!(GoalPolicy::from_json(unknown).is_err());
    }
}
