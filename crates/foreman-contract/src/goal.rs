//! Goal expression validation, `--under <epic>` subtree resolution, and
//! transitive prerequisite closure over a [`Snapshot`].

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::body::{closure_remediation_carrier, parse_holds};
use crate::closure::{GoalClosureNotNeededReason, GoalClosureReview};
use crate::config::{ClosureLoopback, ForemanConfig, parse_config};
use crate::planner::state::design_for;
use crate::snapshot::{GoalIssue, Issue, IssueState, Snapshot, is_local_blocker};

/// Error returned when validating or resolving a goal expression.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("invalid goal: {0}")]
pub struct GoalError(pub String);

/// Version 1 goal selector expression AST.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Expression {
    Type(String),
    Priority(String),
    Label(String),
    Milestone(String),
    Issue(u64),
    Under(u64),
    All(Vec<Expression>),
    Any(Vec<Expression>),
    Not(Box<Expression>),
}

/// Version 1 goal document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Goal {
    pub version: u64,
    pub select: Expression,
}

/// Wrapper for a goal input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalInput {
    pub goal: Goal,
}

/// Reason an issue was included in or excluded from a goal or recovery scope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeInclusion {
    pub issue: u64,
    pub reason: String,
    pub path: Vec<u64>,
}

/// Resolved goal scope attached to a [`crate::planner::Plan`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scope {
    pub goal: Goal,
    pub targets: Vec<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prerequisites: Option<Vec<ScopeInclusion>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery: Option<Vec<ScopeInclusion>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub excluded: Option<Vec<ScopeInclusion>>,
}

/// Returns the set of target and prerequisite issue numbers in `scope`.
pub fn effective_goal(scope: &Scope) -> HashSet<u64> {
    let mut set: HashSet<u64> = scope.targets.iter().copied().collect();
    if let Some(ref prereqs) = scope.prerequisites {
        for item in prereqs {
            set.insert(item.issue);
        }
    }
    set
}

/// Returns an error message when `issue` is outside `scope`, or `None`.
pub fn outside_goal(scope: &Scope, issue: u64) -> Option<String> {
    if effective_goal(scope).contains(&issue) {
        None
    } else {
        Some(format!("#{issue} is outside the goal"))
    }
}

/// Builds a canonical goal selecting descendants `--under <issues...>`.
pub fn goal_under(issues: &[u64]) -> Result<GoalInput, GoalError> {
    if issues.is_empty() {
        return Err(GoalError(
            "under needs at least one issue number".to_owned(),
        ));
    }
    let expr = if issues.len() == 1 {
        serde_json::json!({ "under": issues[0] })
    } else {
        serde_json::json!({
            "any": issues.iter().map(|n| serde_json::json!({ "under": n })).collect::<Vec<_>>()
        })
    };
    let goal = validate_goal(&serde_json::json!({ "version": 1, "select": expr }))?;
    Ok(GoalInput { goal })
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GoalSelectors {
    pub types: Vec<String>,
    pub priorities: Vec<String>,
    pub labels: Vec<String>,
    pub exclude_labels: Vec<String>,
    pub milestones: Vec<String>,
    pub issues: Vec<u64>,
    pub under: Vec<u64>,
}

impl GoalSelectors {
    pub fn is_empty(&self) -> bool {
        self.types.is_empty()
            && self.priorities.is_empty()
            && self.labels.is_empty()
            && self.exclude_labels.is_empty()
            && self.milestones.is_empty()
            && self.issues.is_empty()
            && self.under.is_empty()
    }
}

pub fn goal_from_selectors(selectors: &GoalSelectors) -> Result<Option<GoalInput>, GoalError> {
    fn strings(key: &str, values: &[String]) -> Option<Value> {
        (!values.is_empty()).then(|| {
            serde_json::json!({ "any": values.iter().map(|v| serde_json::json!({ key: v })).collect::<Vec<_>>() })
        })
    }
    fn numbers(key: &str, values: &[u64]) -> Option<Value> {
        (!values.is_empty()).then(|| {
            serde_json::json!({ "any": values.iter().map(|v| serde_json::json!({ key: v })).collect::<Vec<_>>() })
        })
    }
    let mut dimensions: Vec<Value> = [
        strings("type", &selectors.types),
        strings("priority", &selectors.priorities),
        strings("label", &selectors.labels),
        strings("milestone", &selectors.milestones),
        numbers("issue", &selectors.issues),
        numbers("under", &selectors.under),
    ]
    .into_iter()
    .flatten()
    .collect();
    for label in &selectors.exclude_labels {
        dimensions.push(serde_json::json!({ "not": { "label": label } }));
    }
    if dimensions.is_empty() {
        return Ok(None);
    }
    let goal =
        validate_goal(&serde_json::json!({ "version": 1, "select": { "all": dimensions } }))?;
    Ok(Some(GoalInput { goal }))
}

pub fn under_only_roots(goal: &Goal) -> Option<Vec<u64>> {
    match &goal.select {
        Expression::Under(n) => Some(vec![*n]),
        Expression::Any(children) => children
            .iter()
            .map(|child| match child {
                Expression::Under(n) => Some(*n),
                _ => None,
            })
            .collect(),
        _ => None,
    }
}

pub fn positive_under_roots(expr: &Expression) -> Vec<u64> {
    fn walk(expr: &Expression, out: &mut Vec<u64>) {
        match expr {
            Expression::All(children) | Expression::Any(children) => {
                for child in children {
                    walk(child, out);
                }
            }
            Expression::Under(n) => out.push(*n),
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(expr, &mut out);
    out.sort_unstable();
    out.dedup();
    out
}

/// Validates and canonicalizes a version 1 goal JSON value.
pub fn validate_goal(value: &Value) -> Result<Goal, GoalError> {
    let Some(obj) = value.as_object() else {
        return Err(GoalError(
            "expected {version: 1, select: expression}".to_owned(),
        ));
    };
    if obj.len() != 2 || obj.get("version").and_then(Value::as_u64) != Some(1) {
        return Err(GoalError(
            "expected {version: 1, select: expression}".to_owned(),
        ));
    }
    let Some(select_val) = obj.get("select") else {
        return Err(GoalError(
            "expected {version: 1, select: expression}".to_owned(),
        ));
    };
    let mut size = 0usize;
    let select = validate_expression(select_val, 0, &mut size)?;
    Ok(Goal { version: 1, select })
}

fn validate_expression(
    value: &Value,
    depth: usize,
    size: &mut usize,
) -> Result<Expression, GoalError> {
    *size += 1;
    if *size > 1000 || depth > 32 {
        return Err(GoalError(
            "expression exceeds 1000 nodes or depth 32".to_owned(),
        ));
    }
    let Some(obj) = value.as_object() else {
        return Err(GoalError("expected an expression object".to_owned()));
    };
    if obj.len() != 1 {
        return Err(GoalError(
            "each expression must have exactly one key".to_owned(),
        ));
    }
    let Some((key, operand)) = obj.iter().next() else {
        return Err(GoalError(
            "each expression must have exactly one key".to_owned(),
        ));
    };
    match key.as_str() {
        "all" | "any" => validate_operands(key, operand, depth, size),
        "not" => Ok(Expression::Not(Box::new(validate_expression(
            operand,
            depth + 1,
            size,
        )?))),
        "issue" | "under" => {
            let Some(n) = operand.as_u64() else {
                return Err(GoalError(format!("{key} needs a positive issue number")));
            };
            if n < 1 {
                return Err(GoalError(format!("{key} needs a positive issue number")));
            }
            if key == "issue" {
                Ok(Expression::Issue(n))
            } else {
                Ok(Expression::Under(n))
            }
        }
        "type" | "priority" | "label" | "milestone" => {
            let Some(s) = operand.as_str() else {
                return Err(GoalError(format!(
                    "{key} needs a nonempty string of at most 256 characters"
                )));
            };
            if s.trim().is_empty() || s.len() > 256 {
                return Err(GoalError(format!(
                    "{key} needs a nonempty string of at most 256 characters"
                )));
            }
            match key.as_str() {
                "priority" => {
                    let lower = s.to_ascii_lowercase();
                    if !matches!(lower.as_str(), "p0" | "p1" | "p2" | "p3") {
                        return Err(GoalError("priority must be p0..p3".to_owned()));
                    }
                    Ok(Expression::Priority(lower))
                }
                "label" => Ok(Expression::Label(s.to_ascii_lowercase())),
                "type" => Ok(Expression::Type(s.to_owned())),
                "milestone" => Ok(Expression::Milestone(s.to_owned())),
                _ => unreachable!(),
            }
        }
        other => Err(GoalError(format!("unknown selector {other}"))),
    }
}

fn validate_operands(
    key: &str,
    operand: &Value,
    depth: usize,
    size: &mut usize,
) -> Result<Expression, GoalError> {
    let Some(arr) = operand.as_array() else {
        return Err(GoalError(format!("{key} needs 1..1000 operands")));
    };
    if arr.is_empty() || arr.len() > 1000 {
        return Err(GoalError(format!("{key} needs 1..1000 operands")));
    }
    let mut unique: BTreeMap<String, Expression> = BTreeMap::new();
    for child in arr {
        let node = validate_expression(child, depth + 1, size)?;
        let canon = serde_json::to_string(&node)
            .map_err(|err| GoalError(format!("could not canonicalize selector: {err}")))?;
        unique.entry(canon).or_insert(node);
    }
    let mut children: Vec<Expression> = unique.into_values().collect();
    if children.len() == 1 {
        Ok(children.remove(0))
    } else if key == "all" {
        Ok(Expression::All(children))
    } else {
        Ok(Expression::Any(children))
    }
}

/// Collects all leaf predicates inside an [`Expression`].
pub fn expression_leaves(expr: &Expression) -> Vec<&Expression> {
    match expr {
        Expression::All(children) | Expression::Any(children) => {
            children.iter().flat_map(expression_leaves).collect()
        }
        Expression::Not(inner) => expression_leaves(inner),
        leaf => vec![leaf],
    }
}

/// Result of transitive open-blocker prerequisite closure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClosureResult {
    pub prerequisites: Vec<ScopeInclusion>,
    pub excluded: Vec<ScopeInclusion>,
}

/// Computes BFS transitive open local blocked-by closure from `seeds`, respecting `exclude`
/// and `incomplete` callbacks. Each seed path must include at least one issue.
pub fn prerequisite_closure<E, I>(
    snapshot: &Snapshot,
    seeds: Vec<Vec<u64>>,
    selected: &HashSet<u64>,
    exclude: E,
    mut incomplete: I,
) -> Result<ClosureResult, GoalError>
where
    E: Fn(&Issue) -> Option<String>,
    I: FnMut(String) -> Result<(), GoalError>,
{
    let open: HashMap<u64, &Issue> = snapshot.issues.iter().map(|i| (i.number, i)).collect();
    let mut prerequisites = Vec::new();
    let mut excluded = Vec::new();
    let mut sorted_seeds = seeds;
    sorted_seeds.sort_by_key(|p| *p.last().unwrap_or(&0));
    let mut queue: VecDeque<Vec<u64>> = sorted_seeds.into_iter().collect();
    let mut visited: HashSet<u64> = HashSet::new();

    while let Some(path) = queue.pop_front() {
        let number = path_issue(&path)?;
        if !visited.insert(number) {
            continue;
        }
        if visited.len() > 10_000 {
            incomplete(CLOSURE_LIMIT_REASON.to_owned())?;
            exclude_truncated_paths(&mut excluded, &mut visited, path, queue)?;
            break;
        }
        let Some(&issue) = open.get(&number) else {
            let parent = path.len().checked_sub(2).and_then(|i| path.get(i)).copied();
            let parent_str = parent
                .map(|p| format!("#{p}"))
                .unwrap_or_else(|| "#?".to_owned());
            incomplete(format!(
                "inconsistent blocked-by at {parent_str}: open #{number} is missing"
            ))?;
            excluded.push(ScopeInclusion {
                issue: number,
                reason: "missing open blocker".to_owned(),
                path,
            });
            continue;
        };
        let reason = exclude(issue).or_else(|| {
            if issue.blockers_complete == Some(false) {
                Some("incomplete blocked-by".to_owned())
            } else {
                None
            }
        });
        if let Some(r) = reason {
            if r == "incomplete blocked-by" {
                incomplete(format!("incomplete blocked-by at #{number}"))?;
            }
            excluded.push(ScopeInclusion {
                issue: number,
                reason: r,
                path,
            });
            continue;
        }
        if !selected.contains(&number) {
            let prev = path.len().checked_sub(2).and_then(|i| path.get(i)).copied();
            let reason_str = match prev {
                Some(p) => format!("blocks #{p}"),
                None => "blocks #undefined".to_owned(),
            };
            prerequisites.push(ScopeInclusion {
                issue: number,
                reason: reason_str,
                path: path.clone(),
            });
        }
        for blocker in open_local_blockers(issue, &snapshot.repo) {
            let mut next_path = path.clone();
            next_path.push(blocker);
            queue.push_back(next_path);
        }
    }

    Ok(ClosureResult {
        prerequisites,
        excluded,
    })
}

const CLOSURE_LIMIT_REASON: &str = "prerequisite closure exceeds 10000 issues";

fn exclude_truncated_paths(
    excluded: &mut Vec<ScopeInclusion>,
    visited: &mut HashSet<u64>,
    first: Vec<u64>,
    remaining: VecDeque<Vec<u64>>,
) -> Result<(), GoalError> {
    let mut add = |issue, path| {
        excluded.push(ScopeInclusion {
            issue,
            reason: CLOSURE_LIMIT_REASON.to_owned(),
            path,
        })
    };
    add(path_issue(&first)?, first);
    for path in remaining {
        let issue = path_issue(&path)?;
        if visited.insert(issue) {
            add(issue, path);
        }
    }
    Ok(())
}

fn path_issue(path: &[u64]) -> Result<u64, GoalError> {
    path.last()
        .copied()
        .ok_or_else(|| GoalError("empty prerequisite path".to_owned()))
}

fn open_local_blockers(issue: &Issue, repo: &str) -> Vec<u64> {
    let mut blockers: Vec<u64> = issue
        .blocked_by
        .iter()
        .filter(|b| b.state == IssueState::Open && is_local_blocker(b, repo))
        .map(|b| b.number)
        .collect();
    blockers.sort_unstable();
    blockers
}

fn matches_expression(
    issue: &Issue,
    expr: &Expression,
    trees: &HashMap<u64, HashSet<u64>>,
) -> bool {
    match expr {
        Expression::All(children) => children
            .iter()
            .all(|child| matches_expression(issue, child, trees)),
        Expression::Any(children) => children
            .iter()
            .any(|child| matches_expression(issue, child, trees)),
        Expression::Not(inner) => !matches_expression(issue, inner, trees),
        Expression::Type(t) => issue.issue_type.as_deref() == Some(t.as_str()),
        Expression::Priority(p) => issue.has_label(&format!("priority: {p}")),
        Expression::Label(target) => issue.has_label(target),
        Expression::Milestone(m) => issue.milestone.as_ref().is_some_and(|ms| ms.title == *m),
        Expression::Issue(n) => issue.number == *n,
        Expression::Under(root) => trees
            .get(root)
            .is_some_and(|desc| desc.contains(&issue.number)),
    }
}

struct Selection {
    nodes: HashMap<u64, GoalIssue>,
    trees: HashMap<u64, HashSet<u64>>,
    explicit: HashSet<u64>,
    exempt: HashSet<u64>,
}

fn select(
    snapshot: &Snapshot,
    input: &GoalInput,
    config: Option<&ForemanConfig>,
) -> Result<Selection, GoalError> {
    let exempt = config
        .map(|c| c.exempt_issues(&snapshot.issues))
        .unwrap_or_default();
    let nodes = selection_nodes(snapshot)?;
    let mut trees: HashMap<u64, HashSet<u64>> = HashMap::new();
    let mut explicit: HashSet<u64> = HashSet::new();

    for leaf in expression_leaves(&input.goal.select) {
        match leaf {
            Expression::Issue(n) | Expression::Under(n)
                if let Some(config) = config
                    && exempt.contains(n) =>
            {
                return Err(GoalError(config.exempt_refusal(*n)));
            }
            Expression::Issue(n) => {
                if !nodes.contains_key(n) {
                    return Err(GoalError(format!(
                        "issue #{n} is missing; a complete snapshot or GitHub read is required"
                    )));
                }
                explicit.insert(*n);
            }
            Expression::Type(t) => {
                if !snapshot.issue_types.iter().any(|it| it == t) {
                    return Err(GoalError(format!("unknown native issue type {t}")));
                }
            }
            Expression::Label(l) => {
                if !snapshot
                    .labels
                    .iter()
                    .any(|lbl| lbl.eq_ignore_ascii_case(l))
                    && !nodes.values().any(|gi| gi.issue.has_label(l))
                {
                    return Err(GoalError(format!("unknown label {l}")));
                }
            }
            Expression::Priority(p) => {
                let target = format!("priority: {p}");
                if !snapshot
                    .labels
                    .iter()
                    .any(|lbl| lbl.eq_ignore_ascii_case(&target))
                {
                    return Err(GoalError(format!("unknown priority {p}")));
                }
            }
            Expression::Milestone(m) => {
                if !snapshot.milestones.iter().any(|ms| ms.title == *m)
                    && !nodes
                        .values()
                        .any(|gi| gi.issue.milestone.as_ref().is_some_and(|ms| ms.title == *m))
                {
                    return Err(GoalError(format!("unknown milestone {m}")));
                }
            }
            Expression::Under(root) if !trees.contains_key(root) => {
                let mut walk = HierarchyWalk {
                    nodes: &nodes,
                    active: HashSet::new(),
                    visited: HashSet::new(),
                };
                walk.visit(*root, 0)?;
                walk.visited.remove(root);
                trees.insert(*root, walk.visited);
            }
            _ => {}
        }
    }

    Ok(Selection {
        nodes,
        trees,
        explicit,
        exempt,
    })
}

fn selection_nodes(snapshot: &Snapshot) -> Result<HashMap<u64, GoalIssue>, GoalError> {
    if !snapshot.issues.is_empty()
        && snapshot
            .issues
            .iter()
            .all(|issue| issue.selection_complete == Some(false))
    {
        return Err(GoalError(format!(
            "GitHub sync has not loaded issue relations (sub-issues and blocked-by) for {}",
            snapshot.repo
        )));
    }

    for issue in &snapshot.issues {
        if issue.selection_complete == Some(false) {
            return Err(GoalError(format!(
                "incomplete selector information at #{}",
                issue.number
            )));
        }
    }

    let mut nodes: HashMap<u64, GoalIssue> = HashMap::new();
    for issue in &snapshot.issues {
        nodes.insert(
            issue.number,
            GoalIssue {
                issue: issue.clone(),
                state: IssueState::Open,
                closing_pulls: None,
            },
        );
    }
    for gi in snapshot.goal_issues.as_deref().unwrap_or(&[]) {
        nodes.entry(gi.issue.number).or_insert_with(|| gi.clone());
    }
    if nodes.len() > 10_000 {
        return Err(GoalError("hierarchy exceeds 10000 issues".to_owned()));
    }
    Ok(nodes)
}

/// Closed issues whose own fields match the goal's expression; [`resolve_goal`] keeps only
/// explicitly named closed issues as targets.
pub fn closed_goal_matches(snapshot: &Snapshot, input: &GoalInput) -> Result<Vec<u64>, GoalError> {
    let selection = select(snapshot, input, goal_config(snapshot).as_ref())?;
    let mut matches: Vec<_> = matching_closed(&selection, &input.goal.select).collect();
    matches.sort_unstable();
    Ok(matches)
}

fn matching_closed(selection: &Selection, expression: &Expression) -> impl Iterator<Item = u64> {
    selection
        .nodes
        .values()
        .filter(move |node| {
            node.state == IssueState::Closed
                && !selection.exempt.contains(&node.issue.number)
                && matches_expression(&node.issue, expression, &selection.trees)
        })
        .map(|node| node.issue.number)
}

fn bounded(expr: &Expression, negative: bool, dimensions: bool) -> bool {
    match expr {
        Expression::Not(inner) => bounded(inner, !negative, dimensions),
        Expression::All(children) | Expression::Any(children) => {
            let mut bounds = children
                .iter()
                .map(|child| bounded(child, negative, dimensions));
            if matches!(expr, Expression::All(_)) != negative {
                bounds.any(|value| value)
            } else {
                bounds.all(|value| value)
            }
        }
        _ => {
            !negative && (dimensions || matches!(expr, Expression::Issue(_) | Expression::Under(_)))
        }
    }
}

fn positive_leaves(expr: &Expression, negative: bool) -> Vec<&Expression> {
    match expr {
        Expression::Not(inner) => positive_leaves(inner, !negative),
        Expression::All(children) | Expression::Any(children) => children
            .iter()
            .flat_map(|child| positive_leaves(child, negative))
            .collect(),
        leaf if !negative => vec![leaf],
        _ => Vec::new(),
    }
}

pub fn offline_goal_closure_review(snapshot: &Snapshot, input: &GoalInput) -> GoalClosureReview {
    use GoalClosureNotNeededReason::{NoTargets, SingleTarget};
    let expr = &input.goal.select;
    if !bounded(expr, false, true) {
        return GoalClosureReview::permanent("unbounded-expression");
    }
    if !bounded(expr, false, false) {
        return GoalClosureReview::permanent("offline");
    }
    match closed_goal_matches(snapshot, input).as_deref() {
        Ok([]) => GoalClosureReview::NotNeeded { reason: NoTargets },
        Ok([_]) => GoalClosureReview::NotNeeded {
            reason: SingleTarget,
        },
        Ok(_) => GoalClosureReview::permanent("offline"),
        Err(error) => GoalClosureReview::transient(error.to_string(), None),
    }
}

pub struct ClosedGoalSelection<'a> {
    pub numbers: BTreeSet<u64>,
    pub dimensions: Vec<&'a Expression>,
    expression: &'a Expression,
    trees: HashMap<u64, HashSet<u64>>,
    exempt: HashSet<u64>,
}

impl<'a> ClosedGoalSelection<'a> {
    pub fn resolve(snapshot: &Snapshot, input: &'a GoalInput) -> Result<Option<Self>, GoalError> {
        let expression = &input.goal.select;
        if !bounded(expression, false, true) {
            return Ok(None);
        }
        let selection = select(snapshot, input, goal_config(snapshot).as_ref())?;
        let numbers = matching_closed(&selection, expression).collect();
        let dimensions = positive_leaves(expression, false)
            .into_iter()
            .filter(|leaf| {
                matches!(
                    leaf,
                    Expression::Label(_)
                        | Expression::Milestone(_)
                        | Expression::Priority(_)
                        | Expression::Type(_)
                )
            })
            .collect();
        Ok(Some(Self {
            numbers,
            dimensions,
            expression,
            trees: selection.trees,
            exempt: selection.exempt,
        }))
    }

    pub fn matches(&self, issue: &Issue) -> bool {
        !self.exempt.contains(&issue.number)
            && matches_expression(issue, self.expression, &self.trees)
    }
}

#[derive(Clone, Copy)]
enum GoalCandidates {
    OpenOrExplicit,
    IncludeClosed,
}

/// Resolves a goal against the snapshot, including closed issues selected by number.
pub fn resolve_goal(snapshot: &Snapshot, input: &GoalInput) -> Result<Scope, GoalError> {
    resolve_goal_with_config(snapshot, input, goal_config(snapshot).as_ref())
}

/// Resolves a goal using the snapshot's already-parsed configuration, if available.
pub fn resolve_goal_with_config(
    snapshot: &Snapshot,
    input: &GoalInput,
    config: Option<&ForemanConfig>,
) -> Result<Scope, GoalError> {
    resolve(snapshot, input, GoalCandidates::OpenOrExplicit, config)
}

/// Includes all matching closed issues as targets. Prerequisites still come from open work.
pub fn resolve_goal_including_closed(
    snapshot: &Snapshot,
    input: &GoalInput,
) -> Result<Scope, GoalError> {
    resolve(
        snapshot,
        input,
        GoalCandidates::IncludeClosed,
        goal_config(snapshot).as_ref(),
    )
}

pub(crate) fn goal_config(snapshot: &Snapshot) -> Option<ForemanConfig> {
    snapshot
        .config
        .as_deref()
        .and_then(|text| parse_config(text).ok())
}

fn resolve(
    snapshot: &Snapshot,
    input: &GoalInput,
    candidates: GoalCandidates,
    config: Option<&ForemanConfig>,
) -> Result<Scope, GoalError> {
    let selection = select(snapshot, input, config)?;
    let targets = matching_targets(&selection, input, candidates);
    let trees = &selection.trees;
    let mut positive_trees: Vec<&HashSet<u64>> = Vec::new();
    let mut exclusions: Vec<&Expression> = Vec::new();
    collect_selectors(
        &input.goal.select,
        false,
        trees,
        &mut positive_trees,
        &mut exclusions,
    );

    let selected: HashSet<u64> = targets.iter().copied().collect();
    let open_map: HashMap<u64, &Issue> = snapshot.issues.iter().map(|i| (i.number, i)).collect();

    let base_exclusion = |issue: &Issue| -> Option<String> {
        if let Some(config) = config
            && selection.exempt.contains(&issue.number)
        {
            return Some(config.exempt_role(issue.number).to_owned());
        }
        if exclusions
            .iter()
            .any(|expr| matches_expression(issue, expr, trees))
        {
            return Some("excluded by goal".to_owned());
        }
        None
    };
    let exclusion_reason = |issue: &Issue| -> Option<String> {
        if selected.contains(&issue.number) {
            None
        } else {
            base_exclusion(issue)
        }
    };

    let tree_seeds: Vec<Vec<u64>> = targets
        .iter()
        .copied()
        .filter(|n| open_map.contains_key(n) && positive_trees.iter().any(|tree| tree.contains(n)))
        .map(|n| vec![n])
        .collect();

    let mut closure =
        prerequisite_closure(snapshot, tree_seeds, &selected, exclusion_reason, |msg| {
            Err(GoalError(msg))
        })?;

    let mut included: HashSet<u64> = targets.iter().copied().collect();
    for item in &closure.prerequisites {
        included.insert(item.issue);
    }
    for item in &closure.excluded {
        included.insert(item.issue);
    }

    let loopback = config.map_or_else(ClosureLoopback::default, |c| c.lanes.closure_loopback);
    let carriers = remediation_carriers(&selection, &input.goal.select, &targets, loopback);
    let remediations = include_closure_remediations(
        snapshot,
        &carriers,
        &mut included,
        &mut closure,
        exclusion_reason,
    );
    let seeds: Vec<u64> = targets.iter().copied().chain(remediations).collect();

    let scoped = PrerequisiteTargets {
        snapshot,
        targets: &seeds,
        selected: &selected,
        open: open_map,
    };
    include_design_blockers(&scoped, &mut included, &mut closure, exclusion_reason);
    include_hold_blockers(&scoped, &mut included, &mut closure, exclusion_reason)?;

    Ok(Scope {
        goal: input.goal.clone(),
        targets,
        prerequisites: Some(closure.prerequisites),
        excluded: Some(closure.excluded),
        recovery: None,
    })
}

fn matching_targets(
    selection: &Selection,
    input: &GoalInput,
    candidates: GoalCandidates,
) -> Vec<u64> {
    let mut targets: Vec<u64> = selection
        .nodes
        .values()
        .filter(|gi| {
            !selection.exempt.contains(&gi.issue.number)
                && (matches!(candidates, GoalCandidates::IncludeClosed)
                    || gi.state == IssueState::Open
                    || selection.explicit.contains(&gi.issue.number))
                && matches_expression(&gi.issue, &input.goal.select, &selection.trees)
        })
        .map(|gi| gi.issue.number)
        .collect();
    targets.sort_unstable();
    targets
}

/// The goal's targets and its admitted closure remediation issues.
struct PrerequisiteTargets<'a> {
    snapshot: &'a Snapshot,
    targets: &'a [u64],
    selected: &'a HashSet<u64>,
    open: HashMap<u64, &'a Issue>,
}

fn include_design_blockers(
    scoped: &PrerequisiteTargets<'_>,
    included: &mut HashSet<u64>,
    closure: &mut ClosureResult,
    exclusion_reason: impl Fn(&Issue) -> Option<String>,
) {
    for &number in scoped.targets {
        let Some(&target) = scoped.open.get(&number) else {
            continue;
        };
        for blocker in open_local_blockers(target, &scoped.snapshot.repo) {
            let Some(&design) = scoped.open.get(&blocker) else {
                continue;
            };
            if included.contains(&design.number) || design_for(&design.body) != Some(number) {
                continue;
            }
            included.insert(design.number);
            let path = vec![number, design.number];
            if let Some(reason) = exclusion_reason(design) {
                closure.excluded.push(ScopeInclusion {
                    issue: design.number,
                    reason,
                    path,
                });
            } else {
                closure.prerequisites.push(ScopeInclusion {
                    issue: design.number,
                    reason: format!("design for #{number}"),
                    path,
                });
            }
        }
    }
}

fn remediation_carriers(
    selection: &Selection,
    expression: &Expression,
    targets: &[u64],
    loopback: ClosureLoopback,
) -> HashSet<u64> {
    let selects_epics = || {
        positive_leaves(expression, false).iter().all(|leaf| {
            matches!(leaf, Expression::Under(root) if selection.nodes.get(root).is_some_and(
                |node| node.issue.issue_type.as_deref() == Some("Epic")
            ))
        })
    };
    match loopback {
        ClosureLoopback::Off => HashSet::new(),
        ClosureLoopback::EpicOnly if !selects_epics() => HashSet::new(),
        ClosureLoopback::Auto | ClosureLoopback::EpicOnly => targets
            .iter()
            .copied()
            .chain(matching_closed(selection, expression))
            .chain(positive_under_roots(expression))
            .collect(),
    }
}

fn include_closure_remediations(
    snapshot: &Snapshot,
    carriers: &HashSet<u64>,
    included: &mut HashSet<u64>,
    closure: &mut ClosureResult,
    exclusion_reason: impl Fn(&Issue) -> Option<String>,
) -> Vec<u64> {
    let mut remediations = Vec::new();
    for issue in &snapshot.issues {
        let Some(carrier) = closure_remediation_carrier(&issue.body) else {
            continue;
        };
        if !carriers.contains(&carrier) || !included.insert(issue.number) {
            continue;
        }
        let excluded = exclusion_reason(issue);
        let scope = if excluded.is_some() {
            &mut closure.excluded
        } else {
            remediations.push(issue.number);
            &mut closure.prerequisites
        };
        scope.push(ScopeInclusion {
            issue: issue.number,
            reason: excluded.unwrap_or_else(|| format!("closure remediation for #{carrier}")),
            path: vec![carrier, issue.number],
        });
    }
    remediations
}

fn include_hold_blockers(
    scoped: &PrerequisiteTargets<'_>,
    included: &mut HashSet<u64>,
    closure: &mut ClosureResult,
    exclusion_reason: impl Fn(&Issue) -> Option<String>,
) -> Result<(), GoalError> {
    for &number in scoped.targets {
        let Some(&target) = scoped.open.get(&number) else {
            continue;
        };
        let mut holds = parse_holds(&target.body);
        holds.sort_by_key(|h| h.until);
        for hold in holds {
            if !scoped.open.contains_key(&hold.until) {
                continue;
            }
            let is_open_blocker = target.blocked_by.iter().any(|b| {
                b.number == hold.until
                    && b.state == IssueState::Open
                    && is_local_blocker(b, &scoped.snapshot.repo)
            });
            if !is_open_blocker {
                continue;
            }
            let hold_closure = prerequisite_closure(
                scoped.snapshot,
                vec![vec![number, hold.until]],
                scoped.selected,
                &exclusion_reason,
                |msg| Err(GoalError(msg)),
            )?;
            for item in hold_closure.prerequisites {
                if included.insert(item.issue) {
                    let item = if item.issue == hold.until {
                        ScopeInclusion {
                            reason: format!("held by #{number} until #{}", hold.until),
                            ..item
                        }
                    } else {
                        item
                    };
                    closure.prerequisites.push(item);
                }
            }
            for item in hold_closure.excluded {
                if included.insert(item.issue) {
                    closure.excluded.push(item);
                }
            }
        }
    }
    Ok(())
}

struct HierarchyWalk<'a> {
    nodes: &'a HashMap<u64, GoalIssue>,
    active: HashSet<u64>,
    visited: HashSet<u64>,
}

impl HierarchyWalk<'_> {
    fn visit(&mut self, number: u64, depth: usize) -> Result<(), GoalError> {
        if depth > 256 {
            return Err(GoalError("hierarchy exceeds depth 256".to_owned()));
        }
        if self.active.contains(&number) {
            return Err(GoalError(format!("cyclic hierarchy at #{number}")));
        }
        if self.visited.contains(&number) {
            return Ok(());
        }
        let Some(gi) = self.nodes.get(&number) else {
            return Err(GoalError(format!(
                "issue #{number} is missing; a complete snapshot or GitHub read is required"
            )));
        };
        if gi.issue.hierarchy_complete == Some(false) {
            return Err(GoalError(format!("incomplete hierarchy at #{number}")));
        }
        self.active.insert(number);
        for child in &gi.issue.sub_issues {
            let Some(node) = self.nodes.get(&child.number) else {
                return Err(GoalError(format!(
                    "issue #{} is missing; a complete snapshot or GitHub read is required",
                    child.number
                )));
            };
            if node.issue.parent != Some(number) || node.state != child.state {
                return Err(GoalError(format!(
                    "inconsistent hierarchy at #{}",
                    child.number
                )));
            }
            self.visit(child.number, depth + 1)?;
        }
        for node in self.nodes.values() {
            if node.issue.parent == Some(number)
                && !gi
                    .issue
                    .sub_issues
                    .iter()
                    .any(|c| c.number == node.issue.number)
            {
                return Err(GoalError(format!(
                    "incomplete hierarchy at #{number}: missing child #{}",
                    node.issue.number
                )));
            }
        }
        self.active.remove(&number);
        self.visited.insert(number);
        Ok(())
    }
}

fn collect_selectors<'a>(
    expr: &'a Expression,
    negative: bool,
    trees: &'a HashMap<u64, HashSet<u64>>,
    positive_trees: &mut Vec<&'a HashSet<u64>>,
    exclusions: &mut Vec<&'a Expression>,
) {
    match expr {
        Expression::Not(inner) => {
            if !negative {
                exclusions.push(inner.as_ref());
            }
            collect_selectors(inner, !negative, trees, positive_trees, exclusions);
        }
        Expression::All(children) | Expression::Any(children) => {
            for child in children {
                collect_selectors(child, negative, trees, positive_trees, exclusions);
            }
        }
        Expression::Under(root) if !negative => {
            if let Some(tree) = trees.get(root) {
                positive_trees.push(tree);
            }
        }
        _ => {}
    }
}
