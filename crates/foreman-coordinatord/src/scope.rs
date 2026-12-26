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

const CASE_TITLE: &str = "Performance regression: ";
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

    fn of_title(title: &str) -> Option<Self> {
        Self::parse(title.strip_prefix(CASE_TITLE)?.trim())
    }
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
        CaseId::of_title(&issue.title)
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
