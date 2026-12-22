use std::collections::{BTreeMap, HashSet};

use foreman_contract::goal::Expression;
use foreman_contract::snapshot::{Issue, IssueMilestone, IssueState};
use foreman_contract::{GOAL_CLOSURE_CANDIDATE_LIMIT, GoalClosureIssue};
use foreman_protocol::percent_encode_rfc3986;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::{ForemandError, ForemandResult};

use super::{
    Connection, GitHubGateway, IssueReference, NumberedItem, WriteMethod, decode_items,
    default_if_invalid, response_at,
};

const ISSUE_ID_QUERY: &str = "query($owner: String!, $repo: String!, $number: Int!) { repository(owner: $owner, name: $repo) { issue(number: $number) { id } } }";
const OPEN_MILESTONES_QUERY: &str = "query($owner: String!, $repo: String!) { repository(owner: $owner, name: $repo) { milestones(states: [OPEN], first: 100) { nodes { number title } } } }";
const LIVE_ISSUE_QUERY: &str = "query($owner: String!, $repo: String!, $number: Int!) { repository(owner: $owner, name: $repo) { issue(number: $number) { id state stateReason title body issueType { name } milestone { title } labels(first: 100) { nodes { name } } blockedBy(first: 100) { nodes { number repository { nameWithOwner } } } duplicateOf { ... on Issue { number } } subIssues(first: 100) { nodes { number state stateReason body labels(first: 100) { nodes { name } } } } } } }";
const RECENT_ISSUES_QUERY: &str = "query($owner: String!, $repo: String!) { repository(owner: $owner, name: $repo) { issues(first: 100, orderBy: { field: UPDATED_AT, direction: DESC }) { nodes { number state body } } } }";
const CLOSURE_FIELDS: &str = "number state stateReason title body issueType { name } milestone { title state } parent { number repository { nameWithOwner } } labels(first: 100) { totalCount nodes { name } pageInfo { hasNextPage } }";
const CLOSURE_MILESTONE_QUERY: &str = "query($owner: String!, $repo: String!, $title: String!) { repository(owner: $owner, name: $repo) { milestones(query: $title, states: [OPEN, CLOSED], first: 100) { nodes { number title } } } }";
const ADD_BLOCKED_BY: &str = "mutation($issueId: ID!, $blockingIssueId: ID!) { addBlockedBy(input: { issueId: $issueId, blockingIssueId: $blockingIssueId }) { issue { id } } }";
const REMOVE_BLOCKED_BY: &str = "mutation($issueId: ID!, $blockingIssueId: ID!) { removeBlockedBy(input: { issueId: $issueId, blockingIssueId: $blockingIssueId }) { issue { id } } }";
const ADD_SUB_ISSUE: &str = "mutation($issueId: ID!, $subIssueId: ID!) { addSubIssue(input: { issueId: $issueId, subIssueId: $subIssueId }) { issue { id } } }";
const CLOSE_ISSUE_DUPLICATE: &str = "mutation($issueId: ID!, $duplicateIssueId: ID!) { closeIssue(input: { issueId: $issueId, stateReason: DUPLICATE, duplicateIssueId: $duplicateIssueId }) { issue { id } } }";

#[cfg(test)]
#[test]
fn issue_graphql_documents_have_balanced_delimiters() {
    super::assert_graphql_documents(&[
        ISSUE_ID_QUERY,
        OPEN_MILESTONES_QUERY,
        LIVE_ISSUE_QUERY,
        RECENT_ISSUES_QUERY,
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
    pub body: String,
    pub labels: Vec<String>,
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
    pub blocked_by: Vec<(String, u64)>,
    pub sub_issues: Vec<LiveSubIssue>,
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
    title: String,
    #[serde(deserialize_with = "default_if_invalid")]
    body: String,
    #[serde(deserialize_with = "default_if_invalid")]
    issue_type: Option<Name>,
    #[serde(deserialize_with = "default_if_invalid")]
    milestone: Option<MilestoneTitle>,
    #[serde(deserialize_with = "default_if_invalid")]
    duplicate_of: Option<IssueReference>,
    #[serde(deserialize_with = "default_if_invalid")]
    labels: Connection,
    #[serde(deserialize_with = "default_if_invalid")]
    blocked_by: Connection,
    #[serde(deserialize_with = "default_if_invalid")]
    sub_issues: Connection,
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
struct CreatedIssue {
    #[serde(default, deserialize_with = "default_if_invalid")]
    number: Option<u64>,
    #[serde(default, deserialize_with = "default_if_invalid")]
    html_url: Option<String>,
}

#[derive(Default, Deserialize)]
struct Comment {
    #[serde(default, deserialize_with = "default_if_invalid")]
    id: Option<u64>,
    #[serde(default, deserialize_with = "default_if_invalid")]
    body: String,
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
            labels: label_names(&self.labels),
            body: self.body,
        })
    }

    fn into_issue(self, repo: &str) -> LiveIssue {
        LiveIssue {
            state: self.state(),
            state_reason: self.state_reason.map(|s| s.to_ascii_uppercase()),
            duplicate_of: self
                .duplicate_of
                .map(|issue| issue.number)
                .filter(|&n| n > 0),
            title: self.title,
            body: self.body,
            issue_type: self.issue_type.map(|t| t.name),
            milestone: self.milestone.map(|m| m.title),
            labels: label_names(&self.labels),
            blocked_by: decode_items::<IssueReference>(&self.blocked_by.nodes)
                .map(|issue| {
                    let repo = issue.repository.map_or_else(
                        || repo.to_owned(),
                        |r| r.name_with_owner.to_ascii_lowercase(),
                    );
                    (repo, issue.number)
                })
                .collect(),
            sub_issues: decode_items::<Self>(&self.sub_issues.nodes)
                .filter_map(Self::into_sub_issue)
                .collect(),
        }
    }
}

fn label_names(labels: &Connection) -> Vec<String> {
    decode_items::<Name>(&labels.nodes)
        .map(|label| label.name)
        .collect()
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
        let data = self
            .repo_number_query(LIVE_ISSUE_QUERY, number, NumberedItem::Issue)
            .await?;
        let node = data
            .pointer("/repository/issue")
            .filter(|node| !node.is_null())
            .ok_or_else(|| self.not_found("issue", number))?;
        Ok(IssueNode::deserialize(node)
            .unwrap_or_default()
            .into_issue(self.repo))
    }

    pub(crate) async fn recent_issues(&self) -> ForemandResult<Vec<(u64, String, String)>> {
        let data = self.repo_query(RECENT_ISSUES_QUERY, json!({})).await?;
        let nodes =
            response_at::<Vec<Value>>(&data, "/repository/issues/nodes").unwrap_or_default();
        Ok(decode_items::<IssueNode>(&nodes)
            .filter_map(|issue| Some((issue.number?, issue.state(), issue.body)))
            .collect())
    }

    pub(crate) async fn milestone_number(&self, title: &str) -> ForemandResult<Option<u64>> {
        let data = self.repo_query(OPEN_MILESTONES_QUERY, json!({})).await?;
        let nodes =
            response_at::<Vec<Value>>(&data, "/repository/milestones/nodes").unwrap_or_default();
        Ok(decode_items::<Milestone>(&nodes)
            .find_map(|m| (m.title == title && m.number > 0).then_some(m.number)))
    }

    pub(crate) async fn create_issue(&self, issue: NewIssue<'_>) -> ForemandResult<(u64, String)> {
        let data = self
            .write(
                WriteMethod::Post,
                "issues",
                Some(serde_json::to_value(issue)?),
            )
            .await?;
        let created = CreatedIssue::deserialize(data).unwrap_or_default();
        let number = created.number.filter(|&n| n > 0).ok_or_else(|| {
            ForemandError::Plan("GitHub create issue response missing number".into())
        })?;
        let url = created
            .html_url
            .unwrap_or_else(|| format!("https://github.com/{}/issues/{number}", self.repo));
        Ok((number, url))
    }

    pub(crate) async fn patch_issue(&self, issue: u64, payload: Value) -> ForemandResult<()> {
        self.write(
            WriteMethod::Patch,
            &format!("issues/{issue}"),
            Some(payload),
        )
        .await?;
        Ok(())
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

    pub(crate) async fn close_duplicate(&self, issue: u64, duplicate: u64) -> ForemandResult<()> {
        let issue_id = self.issue_id(issue).await?;
        let duplicate_id = self.issue_id(duplicate).await?;
        self.confirm_mutation(
            CLOSE_ISSUE_DUPLICATE,
            json!({ "issueId": issue_id, "duplicateIssueId": duplicate_id }),
            "closeIssue",
            "issue",
        )
        .await
    }

    pub(crate) async fn issue_comments(&self, issue: u64) -> ForemandResult<Vec<(u64, String)>> {
        let path = self.rest_path(&format!("issues/{issue}/comments"))?;
        let comments = self.writer.rest_get_paginated(self.repo, &path).await?;
        Ok(decode_items::<Comment>(&comments)
            .filter_map(|comment| Some((comment.id.filter(|&n| n > 0)?, comment.body)))
            .collect())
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
