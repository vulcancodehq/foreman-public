//! Normalized tracker snapshot types, blocker helpers, JSON snapshot parser,
//! and YAML fixture expansion matching `contract/fixtures/README.md`.

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::config::{MergeMethod, yaml_to_json};
use crate::schema::validate_snapshot;
use crate::vocab::{ISSUE_TYPES, SNAPSHOT_FORMAT_VERSION, vocabulary};

/// Error returned when loading a JSON snapshot or YAML fixture.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{0}")]
pub struct SnapshotError(pub String);

/// Open/closed issue or milestone state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum IssueState {
    Open,
    Closed,
}

/// Native sub-issue reference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueRef {
    pub number: u64,
    pub state: IssueState,
}

/// Native blocked-by reference (optionally cross-repository).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockerRef {
    pub number: u64,
    pub state: IssueState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
}

/// Returns true when `blocker` refers to an issue in `repo`.
pub fn is_local_blocker(blocker: &BlockerRef, repo: &str) -> bool {
    match blocker.repo.as_deref() {
        None => true,
        Some(other) => other.eq_ignore_ascii_case(repo),
    }
}

/// Formats a blocker reference relative to `repo`.
pub fn blocker_name(blocker: &BlockerRef, repo: &str) -> String {
    if is_local_blocker(blocker, repo) {
        format!("#{}", blocker.number)
    } else {
        format!(
            "{}#{}",
            blocker.repo.as_deref().unwrap_or(""),
            blocker.number
        )
    }
}

/// Returns deduplicated, sorted open blocker display names (local blockers first,
/// then cross-repo sorted by lowercase repo name, then issue number).
pub fn open_blocker_names(refs: &[BlockerRef], repo: &str) -> Vec<String> {
    let mut unique: BTreeMap<String, &BlockerRef> = BTreeMap::new();
    for r in refs {
        if r.state != IssueState::Open {
            continue;
        }
        let owner_repo = if is_local_blocker(r, repo) {
            repo
        } else {
            r.repo.as_deref().unwrap_or("")
        };
        let key = format!("{}#{}", owner_repo.to_ascii_lowercase(), r.number);
        unique.entry(key).or_insert(r);
    }
    let mut vals: Vec<&BlockerRef> = unique.into_values().collect();
    vals.sort_by(|a, b| {
        let a_local = is_local_blocker(a, repo);
        let b_local = is_local_blocker(b, repo);
        b_local
            .cmp(&a_local)
            .then_with(|| {
                if !a_local {
                    let ar = a.repo.as_deref().unwrap_or("").to_ascii_lowercase();
                    let br = b.repo.as_deref().unwrap_or("").to_ascii_lowercase();
                    ar.cmp(&br)
                } else {
                    std::cmp::Ordering::Equal
                }
            })
            .then_with(|| a.number.cmp(&b.number))
    });
    vals.into_iter().map(|r| blocker_name(r, repo)).collect()
}

/// Repository milestone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Milestone {
    pub number: u64,
    pub title: String,
    pub state: IssueState,
}

/// Milestone reference attached to an issue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueMilestone {
    pub title: String,
    pub state: IssueState,
}

/// Open issue in a tracker snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Issue {
    pub number: u64,
    pub title: String,
    pub body: String,
    #[serde(rename = "type")]
    pub issue_type: Option<String>,
    pub labels: Vec<String>,
    pub milestone: Option<IssueMilestone>,
    pub parent: Option<u64>,
    pub sub_issues: Vec<IssueRef>,
    pub blocked_by: Vec<BlockerRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hierarchy_complete: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blockers_complete: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection_complete: Option<bool>,
}

impl Issue {
    /// Returns true when this issue carries `target` (ASCII case-insensitive).
    pub fn has_label(&self, target: &str) -> bool {
        self.labels.iter().any(|l| l.eq_ignore_ascii_case(target))
    }
}

/// Check status entry on a commit or pull request.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotCheck {
    pub name: String,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issuer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// Closing PR summary on a goal issue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalClosingPull {
    pub number: u64,
    pub state: String,
    pub checks: Vec<SnapshotCheck>,
}

/// Supplemental open or closed issue used for goal resolution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GoalIssue {
    #[serde(flatten)]
    pub issue: Issue,
    pub state: IssueState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closing_pulls: Option<Vec<GoalClosingPull>>,
}

/// Open pull request in a tracker snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequest {
    pub number: u64,
    pub title: String,
    pub head_ref_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_cross_repository: Option<bool>,
    pub closing_issues: Vec<u64>,
    pub files: Vec<String>,
    pub auto_merge: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checks: Option<Vec<SnapshotCheck>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checks_complete: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_state_status: Option<String>,
}

/// Commit check summary on the default branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MainCommit {
    pub oid: String,
    pub checks: Vec<SnapshotCheck>,
}

/// Base-vs-main comparison status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ComparisonStatus {
    Identical,
    Ahead,
    Behind,
    Diverged,
    Unknown,
}

/// File contents at lane base and main.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileTextPair {
    pub base: Option<String>,
    pub main: Option<String>,
}

/// Comparison between a lane's declared base commit and current default branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaseComparison {
    pub status: ComparisonStatus,
    pub files: Vec<String>,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub texts: Option<BTreeMap<String, FileTextPair>>,
}

/// PNG dimensions parsed from a reference screenshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageDimensions {
    pub width: u64,
    pub height: u64,
}

/// Visual reference image evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReferenceEvidence {
    pub path: String,
    pub digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Distinguishes omitted `image` from explicit `null` (`Some(None)`) or dimensions (`Some(Some(_))`).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_double_option"
    )]
    pub image: Option<Option<ImageDimensions>>,
}

fn deserialize_double_option<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Deserialize::deserialize(deserializer).map(Some)
}

/// Visual scenario evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScenarioEvidence {
    pub path: String,
    pub text: Option<String>,
    pub reference: Option<ReferenceEvidence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Uncertified design record evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UncertifiedEvidence {
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Design directory evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesignDirectoryEvidence {
    pub directory: String,
    pub images: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uncertified: Option<UncertifiedEvidence>,
}

/// Visual QA evidence attached to a snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VisualEvidence {
    pub scenarios: Vec<ScenarioEvidence>,
    pub recipes: BTreeMap<String, Option<Vec<String>>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_viewport_checks: Option<BTreeMap<String, Vec<String>>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub design_directories: Option<Vec<DesignDirectoryEvidence>>,
}

/// Repository merge settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepoSettings {
    pub auto_merge_allowed: bool,
    pub merge_methods_allowed: Vec<MergeMethod>,
}

/// Point-in-time normalized snapshot of a repository tracker (format version 1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub format_version: u64,
    pub repo: String,
    pub fetched_at: String,
    pub default_branch: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_branch_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main_commits: Option<Vec<MainCommit>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_comparisons: Option<BTreeMap<String, BaseComparison>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visual_evidence: Option<VisualEvidence>,
    pub settings: RepoSettings,
    pub required_checks: Vec<String>,
    pub issue_types: Vec<String>,
    pub labels: Vec<String>,
    pub milestones: Vec<Milestone>,
    pub pinned_issues: Vec<u64>,
    pub config: Option<String>,
    pub issues: Vec<Issue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal_issues: Option<Vec<GoalIssue>>,
    pub pull_requests: Vec<PullRequest>,
}

/// Expected lint finding declared in a YAML contract fixture.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpectedFinding {
    pub rule: String,
    pub subject: String,
}

/// Parsed YAML contract fixture (`contract/fixtures/*.yml`).
#[derive(Debug, Clone)]
pub struct ContractFixture {
    pub description: String,
    pub snapshot: Snapshot,
    pub expect: Vec<ExpectedFinding>,
}

/// Parses and validates a versioned JSON snapshot string against `snapshot.schema.json`.
pub fn parse_snapshot_json(text: &str) -> Result<Snapshot, SnapshotError> {
    let value: Value =
        serde_json::from_str(text).map_err(|e| SnapshotError(format!("not valid JSON: {e}")))?;
    let Some(obj) = value.as_object() else {
        return Err(SnapshotError("snapshot is not a JSON object".to_owned()));
    };
    let Some(version) = obj.get("formatVersion") else {
        return Err(SnapshotError(format!(
            "snapshot has no formatVersion; this foreman reads snapshot format {SNAPSHOT_FORMAT_VERSION}"
        )));
    };
    if version.as_u64() != Some(SNAPSHOT_FORMAT_VERSION) {
        return Err(SnapshotError(format!(
            "snapshot has formatVersion {version}; this foreman reads snapshot format {SNAPSHOT_FORMAT_VERSION}"
        )));
    }
    validate_snapshot(&value)
        .map_err(|e| SnapshotError(format!("snapshot does not match snapshot format 1: {e}")))?;
    serde_json::from_value(value).map_err(|e| SnapshotError(e.to_string()))
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawLabel {
    Str(String),
    Map(serde_json::Map<String, Value>),
}

impl RawLabel {
    fn into_string(self) -> Result<String, SnapshotError> {
        match self {
            Self::Str(s) => Ok(s),
            Self::Map(map) => {
                let Some((k, v)) = map.into_iter().next() else {
                    return Err(SnapshotError("invalid label entry: {}".to_owned()));
                };
                let rendered = match v {
                    Value::String(s) => s,
                    Value::Null => String::new(),
                    other => other.to_string(),
                };
                Ok(format!("{k}: {rendered}"))
            }
        }
    }
}

fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Ok(Option::deserialize(deserializer)?.unwrap_or_default())
}

fn decode_labels(raw: Vec<RawLabel>) -> Result<Vec<String>, SnapshotError> {
    raw.into_iter().map(RawLabel::into_string).collect()
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawRef<T> {
    Number(u64),
    Full(T),
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RawFixture {
    description: Option<String>,
    config: Option<String>,
    #[serde(deserialize_with = "deserialize_double_option")]
    expect: Option<Option<Value>>,
    snapshot: Option<RawSnapshot>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct RawSnapshot {
    format_version: Option<u64>,
    repo: Option<String>,
    fetched_at: Option<String>,
    default_branch: Option<String>,
    default_branch_sha: Option<String>,
    main_commits: Option<Vec<MainCommit>>,
    base_comparisons: Option<BTreeMap<String, BaseComparison>>,
    visual_evidence: Option<VisualEvidence>,
    settings: Option<RepoSettings>,
    required_checks: Option<Vec<String>>,
    issue_types: Option<Vec<String>>,
    labels: Option<Vec<RawLabel>>,
    #[serde(
        rename = "labels_missing",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    labels_missing: Vec<RawLabel>,
    #[serde(
        rename = "labels_extra",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    labels_extra: Vec<RawLabel>,
    milestones: Option<Vec<Milestone>>,
    pinned_issues: Option<Vec<u64>>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    issues: Vec<RawIssue>,
    goal_issues: Option<Vec<GoalIssue>>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pull_requests: Vec<RawPullRequest>,
}

fn default_issue_type() -> Option<String> {
    Some("Task".to_owned())
}

fn default_issue_milestone() -> Option<IssueMilestone> {
    Some(IssueMilestone {
        title: "M1".to_owned(),
        state: IssueState::Open,
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawIssue {
    number: u64,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    title: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    body: String,
    #[serde(rename = "type", default = "default_issue_type")]
    issue_type: Option<String>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    labels: Vec<RawLabel>,
    #[serde(default = "default_issue_milestone")]
    milestone: Option<IssueMilestone>,
    #[serde(default)]
    parent: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    sub_issues: Vec<RawRef<IssueRef>>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    blocked_by: Vec<RawRef<BlockerRef>>,
    #[serde(default)]
    hierarchy_complete: Option<bool>,
    #[serde(default)]
    blockers_complete: Option<bool>,
    #[serde(default)]
    selection_complete: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPullRequest {
    number: u64,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    title: String,
    #[serde(default)]
    head_ref_name: Option<String>,
    #[serde(default)]
    head_sha: Option<String>,
    #[serde(default)]
    is_cross_repository: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    closing_issues: Vec<u64>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    files: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    auto_merge: bool,
    #[serde(default)]
    checks: Option<Vec<SnapshotCheck>>,
    #[serde(default)]
    checks_complete: Option<bool>,
    #[serde(default)]
    merge_state_status: Option<String>,
}

fn fixture_areas(config: Option<&str>) -> Vec<String> {
    let areas: Vec<String> = config
        .and_then(|cfg| serde_yaml_ng::from_str::<serde_yaml_ng::Value>(cfg).ok())
        .and_then(|raw| yaml_to_json(raw).ok())
        .and_then(|json| json.get("areas")?.as_array().cloned())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    if areas.is_empty() {
        vec!["app".to_owned()]
    } else {
        areas
    }
}

/// Parses a YAML fixture and expands only its [`Snapshot`] (ignoring any `expect` block).
/// Useful for CLI `--fixture` execution and state/plan fixtures whose `expect` differs from lint.
pub fn parse_fixture_snapshot_yaml(text: &str) -> Result<Snapshot, SnapshotError> {
    parse_fixture_internal(text, false).map(|f| f.snapshot)
}

/// Parses a YAML contract fixture (`contract/fixtures/*.yml`) and expands all defaults
/// documented in `contract/fixtures/README.md`.
pub fn parse_fixture_yaml(text: &str) -> Result<ContractFixture, SnapshotError> {
    parse_fixture_internal(text, true)
}

fn parse_fixture_internal(
    text: &str,
    parse_expect: bool,
) -> Result<ContractFixture, SnapshotError> {
    let raw: serde_yaml_ng::Value = serde_yaml_ng::from_str(text)
        .map_err(|e| SnapshotError(format!("fixture is not valid YAML: {e}")))?;
    let json = yaml_to_json(raw).map_err(SnapshotError)?;
    if !json.is_object() {
        return Err(SnapshotError("fixture must be a YAML mapping".to_owned()));
    }
    let fixture: RawFixture =
        serde_json::from_value(json).map_err(|e| SnapshotError(format!("invalid fixture: {e}")))?;
    let expect: Vec<ExpectedFinding> = match (parse_expect, fixture.expect) {
        (true, Some(opt)) => serde_json::from_value(opt.unwrap_or(Value::Null))
            .map_err(|e| SnapshotError(format!("invalid expect list: {e}")))?,
        _ => Vec::new(),
    };

    let s = fixture.snapshot.unwrap_or_default();
    let missing: HashSet<String> = decode_labels(s.labels_missing)?.into_iter().collect();
    let labels = match s.labels {
        Some(entries) => decode_labels(entries)?,
        None => {
            let mut out: Vec<String> = vocabulary(&fixture_areas(fixture.config.as_deref()))
                .into_iter()
                .filter(|l| !missing.contains(l))
                .collect();
            out.extend(decode_labels(s.labels_extra)?);
            out
        }
    };

    let issues = expand_fixture_issues(s.issues)?;
    let pull_requests = expand_fixture_pulls(s.pull_requests);

    Ok(ContractFixture {
        description: fixture.description.unwrap_or_default(),
        snapshot: Snapshot {
            format_version: s.format_version.unwrap_or(SNAPSHOT_FORMAT_VERSION),
            repo: s.repo.unwrap_or_else(|| "fixture/repo".to_owned()),
            fetched_at: s
                .fetched_at
                .unwrap_or_else(|| "2026-09-27T00:00:00Z".to_owned()),
            default_branch: s.default_branch.unwrap_or_else(|| "main".to_owned()),
            default_branch_sha: s.default_branch_sha,
            main_commits: s.main_commits,
            base_comparisons: s.base_comparisons,
            visual_evidence: s.visual_evidence,
            settings: s.settings.unwrap_or(RepoSettings {
                auto_merge_allowed: true,
                merge_methods_allowed: vec![MergeMethod::Squash],
            }),
            required_checks: s
                .required_checks
                .unwrap_or_else(|| vec!["check".to_owned()]),
            issue_types: s
                .issue_types
                .unwrap_or_else(|| ISSUE_TYPES.iter().map(|t| (*t).to_owned()).collect()),
            labels,
            milestones: s.milestones.unwrap_or_else(|| {
                vec![Milestone {
                    number: 1,
                    title: "M1".to_owned(),
                    state: IssueState::Open,
                }]
            }),
            pinned_issues: s.pinned_issues.unwrap_or_else(|| vec![1]),
            config: fixture.config,
            issues,
            goal_issues: s.goal_issues,
            pull_requests,
        },
        expect,
    })
}
fn expand_fixture_issues(issues: Vec<RawIssue>) -> Result<Vec<Issue>, SnapshotError> {
    let open_numbers: HashSet<u64> = issues.iter().map(|i| i.number).collect();
    let state_of = |number: u64| {
        if open_numbers.contains(&number) {
            IssueState::Open
        } else {
            IssueState::Closed
        }
    };

    issues
        .into_iter()
        .map(|i| {
            Ok(Issue {
                number: i.number,
                title: i.title,
                body: i.body,
                issue_type: i.issue_type,
                labels: decode_labels(i.labels)?,
                milestone: i.milestone,
                parent: i.parent,
                sub_issues: i
                    .sub_issues
                    .into_iter()
                    .map(|r| match r {
                        RawRef::Number(number) => IssueRef {
                            number,
                            state: state_of(number),
                        },
                        RawRef::Full(full) => full,
                    })
                    .collect(),
                blocked_by: i
                    .blocked_by
                    .into_iter()
                    .map(|r| match r {
                        RawRef::Number(number) => BlockerRef {
                            number,
                            state: state_of(number),
                            repo: None,
                        },
                        RawRef::Full(full) => full,
                    })
                    .collect(),
                hierarchy_complete: i.hierarchy_complete,
                blockers_complete: i.blockers_complete,
                selection_complete: i.selection_complete,
            })
        })
        .collect()
}

fn expand_fixture_pulls(pulls: Vec<RawPullRequest>) -> Vec<PullRequest> {
    pulls
        .into_iter()
        .map(|pr| PullRequest {
            number: pr.number,
            title: pr.title,
            head_ref_name: pr.head_ref_name.unwrap_or_else(|| "feat/x".to_owned()),
            head_sha: pr.head_sha,
            is_cross_repository: pr.is_cross_repository,
            closing_issues: pr.closing_issues,
            files: pr.files,
            auto_merge: pr.auto_merge,
            checks: pr.checks,
            checks_complete: pr.checks_complete,
            merge_state_status: pr.merge_state_status,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixture_loader_handles_explicit_nulls_and_strict_expect() {
        let yaml = r#"
description:
snapshot:
  labels: null
  labels_missing:
  labels_extra: null
  issues:
    - number: 2
      title: null
      body:
      type: null
      milestone: null
      labels: null
      subIssues: null
      blockedBy:
  pullRequests:
    - number: 10
      title: null
      closingIssues: null
      files:
      autoMerge: null
"#;
        let parsed = parse_fixture_yaml(yaml).expect("parse fixture with null defaults");
        assert_eq!(parsed.description, "");
        assert!(!parsed.snapshot.labels.is_empty());
        assert_eq!(parsed.snapshot.issues.len(), 1);
        let issue = &parsed.snapshot.issues[0];
        assert_eq!(issue.title, "");
        assert_eq!(issue.body, "");
        assert_eq!(issue.issue_type, None);
        assert_eq!(issue.milestone, None);
        assert!(issue.labels.is_empty());
        assert!(issue.sub_issues.is_empty());
        assert!(issue.blocked_by.is_empty());
        let pr = &parsed.snapshot.pull_requests[0];
        assert_eq!(pr.head_ref_name, "feat/x");
        assert!(!pr.auto_merge);
        assert!(pr.files.is_empty());

        let null_issues = "snapshot:\n  issues:\n  pullRequests:\n";
        let snap = parse_fixture_snapshot_yaml(null_issues).expect("blank issues/PRs default");
        assert!(snap.issues.is_empty());
        assert!(snap.pull_requests.is_empty());

        let null_expect = "snapshot: {}\nexpect: null\n";
        assert!(parse_fixture_yaml(null_expect).is_err());
        assert!(parse_fixture_snapshot_yaml(null_expect).is_ok());
    }
}
