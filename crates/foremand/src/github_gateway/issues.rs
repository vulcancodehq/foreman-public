use std::collections::{BTreeMap, HashSet};

use foreman_contract::check::{IssueComment, decode_issue_comments};
use foreman_contract::goal::Expression;
use foreman_contract::snapshot::{Issue, IssueMilestone, IssueState};
use foreman_contract::{GOAL_CLOSURE_CANDIDATE_LIMIT, GoalClosureIssue};
use foreman_protocol::percent_encode_rfc3986;
use foreman_store::tracker::{IssueSnapshot, IssueVersionWrite};
use foreman_store::{IssueRecord, parse_rfc3339_to_unix};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};

use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};
use crate::tracker_body::body_revision;
use crate::tracker_ops::foreman_block_json_for;

use super::{
    Connection, GitHubGateway, IssueReference, NumberedItem, RepositoryName, WriteMethod,
    decode_items, default_if_invalid, response_at,
};

const ISSUE_ID_QUERY: &str = "query($owner: String!, $repo: String!, $number: Int!) { repository(owner: $owner, name: $repo) { issue(number: $number) { id } } }";
const OPEN_MILESTONES_QUERY: &str = "query($owner: String!, $repo: String!, $title: String!) { repository(owner: $owner, name: $repo) { milestones(query: $title, states: [OPEN], first: 100) { nodes { number title } } } }";
const LIVE_ISSUE_QUERY: &str = "query($owner: String!, $repo: String!, $number: Int!) { repository(owner: $owner, name: $repo) { issue(number: $number) { id number repository { nameWithOwner } state stateReason updatedAt title body issueType { name } milestone { title } labels(first: 100) { pageInfo { hasNextPage } nodes { name } } blockedBy(first: 100) { nodes { number repository { nameWithOwner } } } duplicateOf { ... on Issue { number } } subIssues(first: 100) { nodes { number state stateReason } } } } }";
const RECENT_ISSUES_QUERY: &str = "query($owner: String!, $repo: String!) { repository(owner: $owner, name: $repo) { issues(first: 100, orderBy: { field: UPDATED_AT, direction: DESC }) { nodes { number state title body issueType { name } } } } }";
const SEARCH_ISSUES_QUERY: &str = "query($search: String!, $after: String) { search(type: ISSUE, first: 100, after: $after, query: $search) { nodes { ... on Issue { number state title body issueType { name } } } pageInfo { hasNextPage endCursor } } }";
const MAX_SEARCH_PAGES: usize = 3;
const CLOSURE_FIELDS: &str = "number state stateReason title body issueType { name } milestone { title state } parent { number repository { nameWithOwner } } labels(first: 100) { totalCount nodes { name } pageInfo { hasNextPage } }";
const CLOSURE_MILESTONE_QUERY: &str = "query($owner: String!, $repo: String!, $title: String!) { repository(owner: $owner, name: $repo) { milestones(query: $title, states: [OPEN, CLOSED], first: 100) { nodes { number title } } } }";
const ADD_BLOCKED_BY: &str = "mutation($issueId: ID!, $blockingIssueId: ID!) { addBlockedBy(input: { issueId: $issueId, blockingIssueId: $blockingIssueId }) { issue { id } } }";
const REMOVE_BLOCKED_BY: &str = "mutation($issueId: ID!, $blockingIssueId: ID!) { removeBlockedBy(input: { issueId: $issueId, blockingIssueId: $blockingIssueId }) { issue { id } } }";
const ADD_SUB_ISSUE: &str = "mutation($issueId: ID!, $subIssueId: ID!) { addSubIssue(input: { issueId: $issueId, subIssueId: $subIssueId }) { issue { id } } }";
const CLOSE_ISSUE_DUPLICATE: &str = "mutation($issueId: ID!, $duplicateIssueId: ID!) { closeIssue(input: { issueId: $issueId, stateReason: DUPLICATE, duplicateIssueId: $duplicateIssueId }) { issue { id state updatedAt title body issueType { name } milestone { title } labels(first: 100) { nodes { name } } } } }";

#[cfg(test)]
#[test]
fn issue_graphql_documents_have_balanced_delimiters() {
    super::assert_graphql_documents(&[
        ISSUE_ID_QUERY,
        OPEN_MILESTONES_QUERY,
        LIVE_ISSUE_QUERY,
        RECENT_ISSUES_QUERY,
        SEARCH_ISSUES_QUERY,
        CLOSURE_MILESTONE_QUERY,
        ADD_BLOCKED_BY,
        REMOVE_BLOCKED_BY,
        ADD_SUB_ISSUE,
        CLOSE_ISSUE_DUPLICATE,
    ]);
}

#[derive(Debug, Clone)]
pub(crate) struct LiveSubIssue {
    pub number: u64,
    pub state: String,
    pub state_reason: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct LiveIssue {
    pub state: String,
    pub state_reason: Option<String>,
    pub duplicate_of: Option<u64>,
    pub title: String,
    pub body: String,
    pub issue_type: Option<String>,
    pub milestone: Option<String>,
    pub labels: Vec<String>,
    pub labels_complete: bool,
    pub blocked_by: Vec<(String, u64)>,
    pub sub_issues: Vec<LiveSubIssue>,
    /// GitHub's time for the last update, or 0 when it sent none.
    pub updated_at: i64,
}

impl LiveIssue {
    pub(crate) fn into_record(self, repo: &str, number: u64) -> IssueRecord {
        IssueRecord {
            repo: repo.to_owned(),
            number,
            state: self.state,
            title: self.title,
            foreman_block_json: foreman_block_json_for(&self.body),
            body: self.body,
            labels: self.labels,
            milestone: self.milestone,
            issue_type: self.issue_type,
            updated_at: self.updated_at,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClosureNode {
    number: u64,
    title: String,
    body: String,
    state: IssueState,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    state_reason: Option<String>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    issue_type: Option<Name>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    milestone: Option<IssueMilestone>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    parent: Option<IssueReference>,
    labels: ClosureConnection<Name>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClosureConnection<T> {
    #[serde(alias = "issueCount")]
    total_count: usize,
    nodes: Vec<T>,
    page_info: ClosurePageInfo,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClosurePageInfo {
    has_next_page: bool,
    end_cursor: Option<String>,
}

impl ClosureNode {
    fn into_evidence(self, repo: &str) -> ForemandResult<GoalClosureIssue> {
        let parent = self
            .parent
            .map(|parent| {
                parent
                    .repository
                    .filter(|reference| reference.name_with_owner.eq_ignore_ascii_case(repo))
                    .filter(|_| parent.number > 0)
                    .map(|_| parent.number)
                    .ok_or_else(incomplete_closure_read)
            })
            .transpose()?;
        if self.number == 0
            || (self.state == IssueState::Closed && self.state_reason.is_none())
            || self.labels.page_info.has_next_page
            || self.labels.nodes.len() != self.labels.total_count
        {
            return Err(incomplete_closure_read());
        }
        Ok(GoalClosureIssue {
            issue: Issue {
                number: self.number,
                title: self.title,
                body: self.body,
                issue_type: self.issue_type.map(|t| t.name),
                labels: self
                    .labels
                    .nodes
                    .into_iter()
                    .map(|label| label.name)
                    .collect(),
                milestone: self.milestone,
                parent,
                sub_issues: Vec::new(),
                blocked_by: Vec::new(),
                hierarchy_complete: None,
                blockers_complete: None,
                selection_complete: Some(true),
            },
            state: self.state,
            state_reason: self.state_reason,
        })
    }
}

fn incomplete_closure_read() -> ForemandError {
    ForemandError::Plan("incomplete closed-issue read".into())
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct IssueNode {
    #[serde(deserialize_with = "default_if_invalid")]
    number: Option<u64>,
    #[serde(deserialize_with = "default_if_invalid")]
    state: Option<String>,
    #[serde(deserialize_with = "default_if_invalid")]
    state_reason: Option<String>,
    #[serde(deserialize_with = "default_if_invalid")]
    body: String,
}

/// An issue that may carry a searched marker or title. Every field must be readable.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct IssueCandidate {
    pub number: u64,
    pub title: String,
    pub body: String,
    state: IssueState,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    issue_type: Option<Name>,
}

impl IssueCandidate {
    pub(crate) fn is_open_bug(&self) -> bool {
        let kind = self.issue_type.as_ref();
        self.state == IssueState::Open && kind.is_some_and(|kind| kind.name == "Bug")
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SearchPage {
    nodes: Vec<IssueCandidate>,
    page_info: ClosurePageInfo,
}

pub(crate) enum IssueLookup {
    Found(u64),
    Absent,
    /// More issues match the search than one lookup reads.
    Truncated,
}

#[derive(Deserialize)]
struct IssueIdentity {
    number: u64,
    repository: RepositoryName,
}

/// An issue foremand may store. Every stored field must be present, so that an incomplete reply
/// cannot blank a stored issue.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LiveIssueNode {
    state: IssueState,
    title: String,
    body: String,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    issue_type: Option<Name>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    milestone: Option<MilestoneTitle>,
    labels: LabelNodes,
    #[serde(default, deserialize_with = "default_if_invalid")]
    updated_at: Option<String>,
    #[serde(default, deserialize_with = "default_if_invalid")]
    state_reason: Option<String>,
    #[serde(default, deserialize_with = "default_if_invalid")]
    duplicate_of: Option<IssueReference>,
    #[serde(default, deserialize_with = "default_if_invalid")]
    blocked_by: Connection,
    #[serde(default, deserialize_with = "default_if_invalid")]
    sub_issues: Connection,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LabelNodes {
    #[serde(default)]
    page_info: Option<StrictPageInfo>,
    nodes: Vec<Option<Name>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StrictPageInfo {
    has_next_page: bool,
}

#[derive(Deserialize)]
struct Name {
    name: String,
}

#[derive(Deserialize)]
struct MilestoneTitle {
    title: String,
}

#[derive(Deserialize)]
struct Milestone {
    title: String,
    number: u64,
}

#[derive(Serialize)]
pub(crate) struct NewIssue<'a> {
    pub title: &'a str,
    pub body: &'a str,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    pub labels: &'a [String],
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub issue_type: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub milestone: Option<u64>,
}

#[derive(Default, Deserialize)]
struct CreatedIssueReply {
    #[serde(default, deserialize_with = "default_if_invalid")]
    number: Option<u64>,
    #[serde(default, deserialize_with = "default_if_invalid")]
    html_url: Option<String>,
    #[serde(default, deserialize_with = "default_if_invalid")]
    updated_at: Option<String>,
}

pub(crate) struct CreatedIssue {
    pub number: u64,
    pub url: String,
    /// GitHub's time for the new issue, or 0 when it sent none.
    pub updated_at: i64,
}

/// GitHub's REST API may omit the outer `Option` fields. The inner ones may be `null`.
#[derive(Deserialize)]
struct PatchedIssue {
    state: String,
    title: String,
    #[serde(default, deserialize_with = "present")]
    body: Option<Option<String>>,
    #[serde(default, rename = "type", deserialize_with = "present")]
    issue_type: Option<Option<Name>>,
    #[serde(default, deserialize_with = "present")]
    milestone: Option<Option<MilestoneTitle>>,
    labels: Vec<Name>,
    updated_at: Option<String>,
}

fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    field: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(field).map(Some)
}

/// GitHub's update time, or 0 when it is missing or invalid.
fn update_time(raw: Option<&str>) -> i64 {
    raw.and_then(parse_rfc3339_to_unix).unwrap_or_default()
}

#[derive(Default, Deserialize)]
struct Comment {
    #[serde(default, deserialize_with = "default_if_invalid")]
    id: Option<u64>,
    #[serde(default, deserialize_with = "default_if_invalid")]
    body: String,
}

/// An issue or pull request, as far as it decides whether foremand may comment on it.
#[derive(Deserialize)]
pub(crate) struct IssueThread {
    number: u64,
    state: String,
    locked: bool,
    body: Option<String>,
    pull_request: Option<Value>,
}

impl IssueThread {
    pub(crate) fn body(&self) -> &str {
        self.body.as_deref().unwrap_or_default()
    }

    pub(crate) fn comment_refusal(&self) -> Option<&'static str> {
        if self.pull_request.is_some() {
            Some("is a pull request")
        } else if self.state != "open" {
            Some("is not open")
        } else if self.locked {
            Some("is locked")
        } else {
            None
        }
    }
}

impl IssueNode {
    fn state(&self) -> String {
        self.state.as_deref().unwrap_or("open").to_ascii_lowercase()
    }

    fn into_sub_issue(self) -> Option<LiveSubIssue> {
        Some(LiveSubIssue {
            number: self.number?,
            state: self.state(),
            state_reason: self.state_reason.map(|s| s.to_ascii_uppercase()),
        })
    }
}

impl LiveIssueNode {
    fn into_issue(self, repo: &str) -> LiveIssue {
        let labels_complete = self.labels.page_info.is_some_and(|p| !p.has_next_page)
            && self.labels.nodes.iter().all(Option::is_some);
        LiveIssue {
            state: match self.state {
                IssueState::Open => "open".to_owned(),
                IssueState::Closed => "closed".to_owned(),
            },
            state_reason: self.state_reason.map(|s| s.to_ascii_uppercase()),
            duplicate_of: self
                .duplicate_of
                .map(|issue| issue.number)
                .filter(|&n| n > 0),
            title: self.title,
            body: self.body,
            issue_type: self.issue_type.map(|t| t.name),
            milestone: self.milestone.map(|m| m.title),
            labels: self
                .labels
                .nodes
                .into_iter()
                .flatten()
                .map(|label| label.name)
                .collect(),
            labels_complete,
            blocked_by: decode_items::<IssueReference>(&self.blocked_by.nodes)
                .map(|issue| {
                    let repo = issue.repository.map_or_else(
                        || repo.to_owned(),
                        |r| r.name_with_owner.to_ascii_lowercase(),
                    );
                    (repo, issue.number)
                })
                .collect(),
            sub_issues: decode_items::<IssueNode>(&self.sub_issues.nodes)
                .filter_map(IssueNode::into_sub_issue)
                .collect(),
            updated_at: update_time(self.updated_at.as_deref()),
        }
    }
}

fn encode_label_segment(label: &str) -> ForemandResult<String> {
    if label.is_empty()
        || matches!(label, "." | "..")
        || label.contains(['/', '\\'])
        || label.bytes().any(|b| b.is_ascii_control())
    {
        return Err(ForemandError::InvalidParams(format!(
            "label contains unsafe path characters: {label:?}"
        )));
    }
    Ok(percent_encode_rfc3986(label))
}

pub(crate) fn plan_remove_label_op(repo: &str, issue: u64, label: &str) -> ForemandResult<String> {
    if label.contains('/') {
        Ok(format!(
            "PUT /repos/{repo}/issues/{issue}/labels (remove {label:?})"
        ))
    } else {
        Ok(format!(
            "DELETE /repos/{repo}/issues/{issue}/labels/{}",
            encode_label_segment(label)?
        ))
    }
}

const NO_UPDATE_TIME: &str = "no valid update time";

fn incomplete_reply(op: &str, detail: impl std::fmt::Display) -> ForemandError {
    ForemandError::Plan(format!("GitHub {op} reply is incomplete: {detail}"))
}

fn dated(op: &str, issue: IssueRecord) -> ForemandResult<IssueRecord> {
    if issue.updated_at > 0 {
        Ok(issue)
    } else {
        Err(incomplete_reply(op, NO_UPDATE_TIME))
    }
}

/// How often one version of an issue is compared, if foremand's copy keeps changing during the
/// GitHub read.
const MAX_ISSUE_COMPARISONS: usize = 3;

/// The issue foremand holds after storing one of GitHub's versions of it.
pub(crate) enum StoredIssue {
    Current(IssueRecord),
    /// The given version was out of date, and this newer copy was kept.
    Outdated(IssueRecord),
}

impl StoredIssue {
    pub(crate) fn into_record(self) -> IssueRecord {
        match self {
            Self::Current(issue) | Self::Outdated(issue) => issue,
        }
    }
}

/// Stores one of GitHub's versions of an issue and returns the copy foremand then holds.
pub(crate) async fn store_issue(
    core: &DaemonCore,
    issue: IssueRecord,
) -> ForemandResult<IssueRecord> {
    let (repo, number) = (issue.repo.clone(), issue.number);
    store_issue_version(core, &repo, number, move |_| issue)
        .await
        .map(StoredIssue::into_record)
}

/// Stores `issue` unless foremand holds a newer version, returning the stored copy together with
/// whether `labels` on that exact version were proven complete from GraphQL.
pub(crate) async fn store_issue_checked(
    core: &DaemonCore,
    issue: IssueRecord,
    labels_complete: bool,
) -> ForemandResult<(IssueRecord, bool)> {
    let (repo, number) = (issue.repo.clone(), issue.number);
    let (stored, complete) =
        store_issue_version_checked(core, &repo, number, labels_complete, move |_| issue).await?;
    Ok((stored.into_record(), complete))
}

/// Stores the version of an issue that `version` builds on top of foremand's copy, unless that
/// copy is newer.
///
/// GitHub's times have one-second resolution. If the two versions differ but share a time, this
/// reads the issue from GitHub instead, and compares again if foremand's copy changed meanwhile.
pub(crate) async fn store_issue_version(
    core: &DaemonCore,
    repo: &str,
    number: u64,
    version: impl FnOnce(Option<&IssueRecord>) -> IssueRecord + Clone + Send + 'static,
) -> ForemandResult<StoredIssue> {
    store_issue_version_checked(core, repo, number, false, version)
        .await
        .map(|(stored, _)| stored)
}

async fn store_issue_version_checked(
    core: &DaemonCore,
    repo: &str,
    number: u64,
    labels_complete: bool,
    version: impl FnOnce(Option<&IssueRecord>) -> IssueRecord + Clone + Send + 'static,
) -> ForemandResult<(StoredIssue, bool)> {
    for _ in 0..MAX_ISSUE_COMPARISONS {
        let write = core
            .store
            .store_issue_version(repo, number, version.clone())
            .await?;
        let snapshot = match write {
            IssueVersionWrite::Stored(issue) => {
                return Ok((StoredIssue::Current(issue), labels_complete));
            }
            IssueVersionWrite::Outdated(newer) => return Ok((StoredIssue::Outdated(newer), false)),
            IssueVersionWrite::Undecided(snapshot) => snapshot,
        };
        let github = GitHubGateway::for_repo(core, repo)?;
        let (answer, tie_complete) = match (github.live_issue(number).await, &snapshot.issue) {
            (Err(ForemandError::NotFound { .. }), Some(removed))
                if removed.state.eq_ignore_ascii_case("closed") =>
            {
                return Ok((StoredIssue::Outdated(removed.clone()), false));
            }
            (live, _) => {
                let live = live?;
                let complete = live.labels_complete;
                let rec = dated("issue read", live.into_record(repo, number))?;
                (rec, complete)
            }
        };
        if is_older(&answer, &snapshot) {
            return Err(ForemandError::Plan(format!(
                "GitHub returned an out-of-date copy of {repo}#{number}"
            )));
        }
        if core.store.replace_issue(snapshot, answer.clone()).await? {
            return Ok((StoredIssue::Current(answer), tie_complete));
        }
    }
    Err(ForemandError::Conflict(format!(
        "{repo}#{number} kept changing while it was read from GitHub; try again"
    )))
}

fn is_older(answer: &IssueRecord, snapshot: &IssueSnapshot) -> bool {
    snapshot
        .issue
        .as_ref()
        .is_some_and(|stored| answer.updated_at < stored.updated_at)
}

/// Stores an issue foremand just created. If a webhook already brought GitHub's own version of it,
/// that one is kept.
pub(crate) async fn store_created_issue(
    core: &DaemonCore,
    issue: IssueRecord,
) -> ForemandResult<()> {
    core.store.store_issue_versions(vec![issue]).await?;
    Ok(())
}

/// Why `issue` no longer has the body a command relies on, or `None` if it still has it.
pub(crate) fn body_conflict(issue: &IssueRecord, expected_body: &str) -> Option<String> {
    (issue.body != expected_body).then(|| {
        format!(
            "concurrent-edit: live body revision {} differs from expected revision {}",
            body_revision(&issue.body),
            body_revision(expected_body)
        )
    })
}

/// Splits a failed GitHub step, which a command reports in its result, from a failed store.
pub(crate) fn github_step<T>(
    result: ForemandResult<T>,
) -> ForemandResult<Result<T, ForemandError>> {
    match result {
        Err(err @ ForemandError::Store(_)) => Err(err),
        result => Ok(result),
    }
}

impl GitHubGateway<'_> {
    pub(crate) async fn goal_closure_issues(
        &self,
        numbers: &[u64],
    ) -> ForemandResult<BTreeMap<u64, GoalClosureIssue>> {
        let mut issues = BTreeMap::new();
        for batch in numbers.chunks(100) {
            let fields = batch
                .iter()
                .map(|number| format!("i{number}: issue(number: {number}) {{ {CLOSURE_FIELDS} }} "))
                .collect::<String>();
            let query = format!(
                "query($owner: String!, $repo: String!) {{ repository(owner: $owner, name: $repo) {{ {fields} }} }}"
            );
            let data = self.repo_query(&query, json!({})).await?;
            for number in batch {
                let issue = response_at::<ClosureNode>(&data, &format!("/repository/i{number}"))
                    .filter(|issue| issue.number == *number)
                    .ok_or_else(incomplete_closure_read)?;
                issues.insert(*number, issue.into_evidence(self.repo)?);
            }
        }
        Ok(issues)
    }

    pub(crate) async fn closed_goal_dimension(
        &self,
        dimension: &Expression,
    ) -> ForemandResult<Option<BTreeMap<u64, GoalClosureIssue>>> {
        let filter = match dimension {
            Expression::Type(issue_type) => {
                let query = format!(
                    "query($search: String!, $after: String) {{ search(type: ISSUE, first: 100, after: $after, query: $search) {{ issueCount nodes {{ ... on Issue {{ {CLOSURE_FIELDS} }} }} pageInfo {{ hasNextPage endCursor }} }} }}"
                );
                let search = format!(
                    "repo:{} is:issue is:closed type:{}",
                    self.repo,
                    json!(issue_type)
                );
                return self
                    .closed_goal_pages(&query, json!({ "search": search }), "/search")
                    .await;
            }
            Expression::Label(label) => json!({ "labels": [label] }),
            Expression::Priority(priority) => {
                json!({ "labels": [format!("priority: {priority}")] })
            }
            Expression::Milestone(title) => {
                let data = self
                    .repo_query(CLOSURE_MILESTONE_QUERY, json!({ "title": title }))
                    .await?;
                let milestone =
                    response_at::<Vec<Milestone>>(&data, "/repository/milestones/nodes")
                        .and_then(|nodes| {
                            nodes
                                .into_iter()
                                .find(|node| node.title == *title && node.number > 0)
                        })
                        .ok_or_else(incomplete_closure_read)?;
                json!({ "milestoneNumber": milestone.number.to_string() })
            }
            _ => return Err(incomplete_closure_read()),
        };
        let query = format!(
            "query($owner: String!, $repo: String!, $after: String, $filter: IssueFilters!) {{ repository(owner: $owner, name: $repo) {{ issues(states: CLOSED, first: 100, after: $after, filterBy: $filter) {{ totalCount nodes {{ {CLOSURE_FIELDS} }} pageInfo {{ hasNextPage endCursor }} }} }} }}"
        );
        self.closed_goal_pages(&query, json!({ "filter": filter }), "/repository/issues")
            .await
    }

    async fn closed_goal_pages(
        &self,
        query: &str,
        mut variables: Value,
        pointer: &str,
    ) -> ForemandResult<Option<BTreeMap<u64, GoalClosureIssue>>> {
        let (mut expected, mut issues, mut cursors) = (None, BTreeMap::new(), HashSet::new());
        variables["after"] = Value::Null;
        loop {
            let data = self.repo_query(query, variables.clone()).await?;
            let page = response_at::<ClosureConnection<ClosureNode>>(&data, pointer)
                .ok_or_else(incomplete_closure_read)?;
            if expected.is_some_and(|count| count != page.total_count) {
                return Err(incomplete_closure_read());
            }
            if page.total_count > GOAL_CLOSURE_CANDIDATE_LIMIT {
                return Ok(None);
            }
            expected = Some(page.total_count);
            if page.nodes.is_empty() && page.page_info.has_next_page {
                return Err(incomplete_closure_read());
            }
            for node in page.nodes {
                if node.state != IssueState::Closed
                    || issues
                        .insert(node.number, node.into_evidence(self.repo)?)
                        .is_some()
                {
                    return Err(incomplete_closure_read());
                }
            }
            if !page.page_info.has_next_page && issues.len() == page.total_count {
                return Ok(Some(issues));
            }
            let cursor = page
                .page_info
                .end_cursor
                .filter(|cursor| {
                    page.page_info.has_next_page
                        && issues.len() < page.total_count
                        && !cursor.is_empty()
                        && cursors.insert(cursor.clone())
                })
                .ok_or_else(incomplete_closure_read)?;
            variables["after"] = json!(cursor);
        }
    }

    pub(crate) async fn live_issue(&self, number: u64) -> ForemandResult<LiveIssue> {
        let op = "issue read";
        let mut data = self
            .repo_number_query(LIVE_ISSUE_QUERY, number, NumberedItem::Issue)
            .await?;
        let node = data
            .get_mut("repository")
            .and_then(Value::as_object_mut)
            .ok_or_else(|| incomplete_reply(op, "no repository"))?
            .remove("issue")
            .filter(|node| !node.is_null())
            .ok_or_else(|| self.not_found("issue", number))?;
        let IssueIdentity {
            number: found,
            repository,
        } = Deserialize::deserialize(&node).map_err(|err| incomplete_reply(op, err))?;
        if found != number || !repository.name_with_owner.eq_ignore_ascii_case(self.repo) {
            return Err(self.not_found("issue", number));
        }
        LiveIssueNode::deserialize(node)
            .map(|node| node.into_issue(self.repo))
            .map_err(|err| incomplete_reply(op, err))
    }

    /// Reads the issue as foremand stores it.
    pub(crate) async fn current_issue(&self, number: u64) -> ForemandResult<IssueRecord> {
        let live = self.live_issue(number).await?;
        dated(
            "issue read",
            live.into_record(self.slug()?.as_str(), number),
        )
    }

    /// Reads the issue and stores it, for changes whose reply carries no time. Returns the copy
    /// foremand then holds together with whether the GitHub label list was complete.
    pub(crate) async fn refresh_issue_checked(
        &self,
        core: &DaemonCore,
        number: u64,
    ) -> ForemandResult<(IssueRecord, bool)> {
        let slug = self.slug()?;
        let snapshot = core.store.issue_snapshot(slug.as_str(), number).await?;
        let live = self.live_issue(number).await?;
        let labels_complete = live.labels_complete;
        let current = dated("issue read", live.into_record(slug.as_str(), number))?;
        if !is_older(&current, &snapshot)
            && core.store.replace_issue(snapshot, current.clone()).await?
        {
            return Ok((current, labels_complete));
        }
        store_issue_checked(core, current, labels_complete).await
    }

    pub(crate) async fn recent_issues(&self) -> ForemandResult<Vec<(u64, String, String)>> {
        let data = self.repo_query(RECENT_ISSUES_QUERY, json!({})).await?;
        let nodes =
            response_at::<Vec<Value>>(&data, "/repository/issues/nodes").unwrap_or_default();
        Ok(decode_items::<IssueNode>(&nodes)
            .filter_map(|issue| Some((issue.number?, issue.state(), issue.body)))
            .collect())
    }

    /// Looks for an issue among the recently updated ones, which a search may not list yet, and then
    /// in a few pages of each search.
    pub(crate) async fn find_issue(
        &self,
        searches: &[String],
        matches: impl Fn(&IssueCandidate) -> bool,
    ) -> ForemandResult<IssueLookup> {
        let op = "issue search";
        let found = |issues: &[IssueCandidate]| {
            let issue = issues.iter().find(|issue| matches(issue));
            issue.map(|issue| IssueLookup::Found(issue.number))
        };
        let data = self.repo_query(RECENT_ISSUES_QUERY, json!({})).await?;
        let recent: Vec<IssueCandidate> = response_at(&data, "/repository/issues/nodes")
            .ok_or_else(|| incomplete_reply(op, "unreadable recent issues"))?;
        if let Some(found) = found(&recent) {
            return Ok(found);
        }
        'searches: for search in searches {
            let mut after = Value::Null;
            for _ in 0..MAX_SEARCH_PAGES {
                let variables = json!({ "search": search, "after": after });
                let data = self.repo_query(SEARCH_ISSUES_QUERY, variables).await?;
                let page: SearchPage = response_at(&data, "/search")
                    .ok_or_else(|| incomplete_reply(op, "an unreadable page"))?;
                if let Some(found) = found(&page.nodes) {
                    return Ok(found);
                }
                if !page.page_info.has_next_page {
                    continue 'searches;
                }
                after = json!(page.page_info.end_cursor);
            }
            return Ok(IssueLookup::Truncated);
        }
        Ok(IssueLookup::Absent)
    }

    pub(crate) async fn milestone_number(&self, title: &str) -> ForemandResult<Option<u64>> {
        let data = self
            .repo_query(OPEN_MILESTONES_QUERY, json!({ "title": title }))
            .await?;
        let nodes =
            response_at::<Vec<Value>>(&data, "/repository/milestones/nodes").unwrap_or_default();
        Ok(decode_items::<Milestone>(&nodes)
            .find_map(|m| (m.title == title && m.number > 0).then_some(m.number)))
    }

    pub(crate) async fn create_issue(&self, issue: NewIssue<'_>) -> ForemandResult<CreatedIssue> {
        let data = self
            .write(
                WriteMethod::Post,
                "issues",
                Some(serde_json::to_value(issue)?),
            )
            .await?;
        let created = CreatedIssueReply::deserialize(data).unwrap_or_default();
        let number = created.number.filter(|&n| n > 0).ok_or_else(|| {
            ForemandError::Plan("GitHub create issue response missing number".into())
        })?;
        let url = created
            .html_url
            .unwrap_or_else(|| format!("https://github.com/{}/issues/{number}", self.repo));
        Ok(CreatedIssue {
            number,
            url,
            updated_at: update_time(created.updated_at.as_deref()),
        })
    }

    /// Changes an issue and returns the whole issue from GitHub's reply, or from a read that
    /// confirms it if the reply omits a field.
    pub(crate) async fn patch_issue(
        &self,
        number: u64,
        payload: Value,
    ) -> ForemandResult<IssueRecord> {
        let reply = self
            .write(
                WriteMethod::Patch,
                &format!("issues/{number}"),
                Some(payload),
            )
            .await?;
        let op = "issue edit";
        let issue = PatchedIssue::deserialize(reply).map_err(|err| incomplete_reply(op, err))?;
        if !matches!(issue.state.as_str(), "open" | "closed") {
            return Err(incomplete_reply(op, "unknown state"));
        }
        let updated_at = update_time(issue.updated_at.as_deref());
        if updated_at <= 0 {
            return Err(incomplete_reply(op, NO_UPDATE_TIME));
        }
        let (Some(body), Some(issue_type), Some(milestone)) =
            (issue.body, issue.issue_type, issue.milestone)
        else {
            let current = self.current_issue(number).await?;
            return if current.updated_at < updated_at {
                Err(incomplete_reply(op, "the issue read after it is older"))
            } else {
                Ok(current)
            };
        };
        let body = body.unwrap_or_default();
        Ok(IssueRecord {
            repo: self.slug()?.as_str().to_owned(),
            number,
            state: issue.state,
            title: issue.title,
            foreman_block_json: foreman_block_json_for(&body),
            body,
            labels: issue.labels.into_iter().map(|label| label.name).collect(),
            milestone: milestone.map(|milestone| milestone.title),
            issue_type: issue_type.map(|kind| kind.name),
            updated_at,
        })
    }

    pub(crate) async fn add_labels(&self, issue: u64, labels: &[String]) -> ForemandResult<()> {
        if !labels.is_empty() {
            self.write(
                WriteMethod::Post,
                &format!("issues/{issue}/labels"),
                Some(json!({ "labels": labels })),
            )
            .await?;
        }
        Ok(())
    }

    pub(crate) async fn remove_label(
        &self,
        issue: u64,
        label: &str,
        current_labels: &[String],
    ) -> ForemandResult<()> {
        if label.contains('/') {
            let remaining: Vec<_> = current_labels
                .iter()
                .filter(|l| !l.eq_ignore_ascii_case(label))
                .collect();
            self.write(
                WriteMethod::Put,
                &format!("issues/{issue}/labels"),
                Some(json!({ "labels": remaining })),
            )
            .await?;
        } else {
            let encoded = encode_label_segment(label)?;
            self.write(
                WriteMethod::Delete,
                &format!("issues/{issue}/labels/{encoded}"),
                None,
            )
            .await?;
        }
        Ok(())
    }

    async fn issue_id(&self, issue: u64) -> ForemandResult<String> {
        let data = self
            .repo_number_query(ISSUE_ID_QUERY, issue, NumberedItem::Issue)
            .await?;
        response_at::<String>(&data, "/repository/issue/id")
            .map(|id| id.trim().to_owned())
            .filter(|id| !id.is_empty())
            .ok_or_else(|| self.not_found("issue", issue))
    }

    pub(crate) async fn blocked_by(
        &self,
        issue: u64,
        blocker_repo: &str,
        blocker: u64,
        remove: bool,
    ) -> ForemandResult<()> {
        let issue_id = self.issue_id(issue).await?;
        let blocker_id = GitHubGateway::new(self.writer, blocker_repo)
            .issue_id(blocker)
            .await?;
        let (query, op) = if remove {
            (REMOVE_BLOCKED_BY, "removeBlockedBy")
        } else {
            (ADD_BLOCKED_BY, "addBlockedBy")
        };
        self.confirm_mutation(
            query,
            json!({ "issueId": issue_id, "blockingIssueId": blocker_id }),
            op,
            "issue",
        )
        .await
    }

    pub(crate) async fn add_sub_issue(&self, parent: u64, child: u64) -> ForemandResult<()> {
        let parent = self.issue_id(parent).await?;
        let child = self.issue_id(child).await?;
        self.confirm_mutation(
            ADD_SUB_ISSUE,
            json!({ "issueId": parent, "subIssueId": child }),
            "addSubIssue",
            "issue",
        )
        .await
    }

    /// Closes an issue and returns the whole issue as GitHub's reply shows it.
    pub(crate) async fn close_duplicate(
        &self,
        issue: u64,
        duplicate: u64,
    ) -> ForemandResult<IssueRecord> {
        let issue_id = self.issue_id(issue).await?;
        let duplicate_id = self.issue_id(duplicate).await?;
        let op = "closeIssue";
        let node = self
            .mutate_node(
                CLOSE_ISSUE_DUPLICATE,
                json!({ "issueId": issue_id, "duplicateIssueId": duplicate_id }),
                op,
                "issue",
            )
            .await?;
        let repo = self.slug()?;
        let closed = LiveIssueNode::deserialize(node)
            .map_err(|err| incomplete_reply(op, err))?
            .into_issue(repo.as_str());
        dated(op, closed.into_record(repo.as_str(), issue))
    }

    pub(crate) async fn issue_comments(&self, issue: u64) -> ForemandResult<Vec<(u64, String)>> {
        let path = self.rest_path(&format!("issues/{issue}/comments"))?;
        let comments = self.writer.rest_get_paginated(self.repo, &path).await?;
        Ok(decode_items::<Comment>(&comments)
            .filter_map(|comment| Some((comment.id.filter(|&n| n > 0)?, comment.body)))
            .collect())
    }

    /// Reads every comment, or fails if any page or field is unreadable.
    pub(crate) async fn issue_comments_strict(
        &self,
        issue: u64,
    ) -> ForemandResult<Vec<IssueComment>> {
        let path = self.rest_path(&format!("issues/{issue}/comments"))?;
        let comments = self.writer.rest_get_paginated(self.repo, &path).await?;
        decode_issue_comments(&comments).map_err(ForemandError::Plan)
    }

    pub(crate) async fn issue_thread(&self, number: u64) -> ForemandResult<IssueThread> {
        let path = self.rest_path(&format!("issues/{number}"))?;
        let reply = self.writer.rest_get(self.repo, &path).await?;
        IssueThread::deserialize(reply)
            .map_err(|err| incomplete_reply("issue read", err))
            .and_then(|thread| {
                (thread.number == number)
                    .then_some(thread)
                    .ok_or_else(|| self.not_found("issue", number))
            })
    }

    pub(crate) async fn post_comment(&self, issue: u64, body: &str) -> ForemandResult<Option<u64>> {
        let data = self
            .write(
                WriteMethod::Post,
                &format!("issues/{issue}/comments"),
                Some(json!({ "body": body })),
            )
            .await?;
        Ok(Comment::deserialize(data)
            .ok()
            .and_then(|comment| comment.id)
            .filter(|&n| n > 0))
    }
}
