use std::collections::{BTreeMap, HashSet};

use foreman_github::GitHubError;
use foreman_protocol::ProjectBoardStatus;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::error::{ForemandError, ForemandResult};

use super::{
    Connection, GitHubGateway, PageInfo, RepositoryName, WriteMethod, decode_items,
    default_if_invalid, response_at,
};

const MAX_GRAPHQL_PAGES: usize = 25;
const BOARD_STATUSES: [ProjectBoardStatus; 5] = [
    ProjectBoardStatus::Backlog,
    ProjectBoardStatus::Ready,
    ProjectBoardStatus::InProgress,
    ProjectBoardStatus::InReview,
    ProjectBoardStatus::Done,
];

const REPO_LABELS_QUERY: &str = "\
query($owner: String!, $name: String!, $after: String) {
  repository(owner: $owner, name: $name) {
    labels(first: 100, after: $after) {
      pageInfo { hasNextPage endCursor }
      nodes { name }
    }
  }
}";

const PROJECT_BOARD_QUERY: &str = "\
query($owner: String!, $number: Int!, $after: String) {
  repositoryOwner(login: $owner) {
    ... on ProjectV2Owner {
      projectV2(number: $number) {
        id
        field(name: \"Status\") {
          ... on ProjectV2SingleSelectField {
            id
            options { id name }
          }
        }
        items(first: 100, after: $after, archivedStates: [ARCHIVED, NOT_ARCHIVED]) {
          pageInfo { hasNextPage endCursor }
          nodes {
            id
            isArchived
            fieldValueByName(name: \"Status\") {
              ... on ProjectV2ItemFieldSingleSelectValue { optionId }
            }
            content {
              __typename
              ... on Issue {
                number
                state
                repository { nameWithOwner }
              }
            }
          }
        }
      }
    }
  }
}";

const ISSUE_NODE_ID_QUERY: &str = "\
query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    issue(number: $number) { id }
  }
}";

const ADD_PROJECT_ITEM_MUTATION: &str = "\
mutation($projectId: ID!, $contentId: ID!) {
  addProjectV2ItemById(input: { projectId: $projectId, contentId: $contentId }) {
    item { id }
  }
}";

const SET_PROJECT_STATUS_MUTATION: &str = "\
mutation($projectId: ID!, $itemId: ID!, $fieldId: ID!, $optionId: String!) {
  updateProjectV2ItemFieldValue(input: {
    projectId: $projectId,
    itemId: $itemId,
    fieldId: $fieldId,
    value: { singleSelectOptionId: $optionId }
  }) {
    projectV2Item { id }
  }
}";

#[cfg(test)]
#[test]
fn project_graphql_documents_have_balanced_delimiters() {
    super::assert_graphql_documents(&[
        REPO_LABELS_QUERY,
        PROJECT_BOARD_QUERY,
        ISSUE_NODE_ID_QUERY,
        ADD_PROJECT_ITEM_MUTATION,
        SET_PROJECT_STATUS_MUTATION,
    ]);
}

pub(crate) struct ProjectItem {
    pub id: String,
    pub is_archived: bool,
    pub issue_number: u64,
    pub closed: bool,
    pub current_status_option_id: Option<String>,
}

pub(crate) struct ProjectBoard {
    pub id: String,
    pub items: Vec<ProjectItem>,
    field_id: String,
    options: BTreeMap<ProjectBoardStatus, String>,
}

impl ProjectBoard {
    pub(crate) fn option_id(&self, status: ProjectBoardStatus) -> &str {
        &self.options[&status]
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ProjectPage {
    #[serde(deserialize_with = "default_if_invalid")]
    id: String,
    #[serde(deserialize_with = "default_if_invalid")]
    field: ProjectField,
    #[serde(deserialize_with = "default_if_invalid")]
    items: Connection,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ProjectField {
    #[serde(deserialize_with = "default_if_invalid")]
    id: String,
    #[serde(deserialize_with = "default_if_invalid")]
    options: Option<Vec<Value>>,
}

#[derive(Deserialize)]
struct StatusOption {
    id: String,
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProjectItemNode {
    id: String,
    #[serde(default, deserialize_with = "default_if_invalid")]
    is_archived: bool,
    content: ProjectIssue,
    #[serde(default, deserialize_with = "default_if_invalid")]
    field_value_by_name: Option<SingleSelectValue>,
}

#[derive(Deserialize)]
struct ProjectIssue {
    #[serde(rename = "__typename")]
    kind: String,
    number: u64,
    repository: RepositoryName,
    #[serde(default, deserialize_with = "default_if_invalid")]
    state: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SingleSelectValue {
    option_id: String,
}

impl ProjectItemNode {
    fn into_item(self, repo: &str) -> Option<ProjectItem> {
        if self.id.is_empty()
            || self.content.kind != "Issue"
            || !self
                .content
                .repository
                .name_with_owner
                .eq_ignore_ascii_case(repo)
        {
            return None;
        }
        Some(ProjectItem {
            id: self.id,
            is_archived: self.is_archived,
            issue_number: self.content.number,
            closed: self
                .content
                .state
                .is_some_and(|s| s.eq_ignore_ascii_case("CLOSED")),
            current_status_option_id: self.field_value_by_name.map(|v| v.option_id),
        })
    }
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct LabelsPage {
    #[serde(deserialize_with = "default_if_invalid")]
    nodes: Option<Vec<Value>>,
    #[serde(deserialize_with = "default_if_invalid")]
    page_info: PageInfo,
}

#[derive(Deserialize)]
struct Label {
    name: String,
}

#[derive(Deserialize)]
struct LabelError {
    code: String,
}

pub(crate) fn is_label_already_exists(err: &ForemandError) -> bool {
    let ForemandError::GitHub(gh) = err else {
        return false;
    };
    let GitHubError::Api {
        status: 422,
        body: Some(body),
        ..
    } = gh.root_cause()
    else {
        return false;
    };
    #[derive(Deserialize)]
    struct ValidationErrors {
        errors: Vec<Value>,
    }
    serde_json::from_str::<ValidationErrors>(body).is_ok_and(|response| {
        decode_items::<LabelError>(&response.errors).any(|error| error.code == "already_exists")
    })
}

#[derive(Default)]
struct Pagination {
    after: Option<String>,
    seen: HashSet<String>,
}

impl Pagination {
    fn advance(&mut self, info: PageInfo, subject: &str) -> ForemandResult<bool> {
        if !info.has_next_page {
            return Ok(false);
        }
        let cursor = info.end_cursor.filter(|s| !s.is_empty()).ok_or_else(|| {
            ForemandError::Plan(format!(
                "{subject} pagination returned hasNextPage without endCursor"
            ))
        })?;
        if !self.seen.insert(cursor.clone()) {
            return Err(ForemandError::Plan(format!(
                "{subject} pagination stalled on repeated endCursor"
            )));
        }
        self.after = Some(cursor);
        Ok(true)
    }
}

fn parse_status_options(
    nodes: Option<Vec<Value>>,
) -> ForemandResult<BTreeMap<ProjectBoardStatus, String>> {
    let nodes = nodes.ok_or_else(|| {
        ForemandError::Plan("projectV2 Status field missing options array".into())
    })?;
    let mut options = BTreeMap::new();
    for option in decode_items::<StatusOption>(&nodes).filter(|o| !o.id.is_empty()) {
        let status = BOARD_STATUSES
            .into_iter()
            .find(|status| option.name.eq_ignore_ascii_case(status.display_name()));
        if let Some(status) = status
            && options.insert(status, option.id).is_some()
        {
            return Err(ForemandError::Plan(format!(
                "projectV2 Status field has ambiguous duplicate option {:?}",
                status.display_name()
            )));
        }
    }
    Ok(options)
}

impl GitHubGateway<'_> {
    pub(crate) async fn existing_labels(&self) -> ForemandResult<HashSet<String>> {
        let slug = self.slug()?;
        let mut paging = Pagination::default();
        let mut names = HashSet::new();
        for _ in 0..MAX_GRAPHQL_PAGES {
            let data = self
                .writer
                .graphql_query(
                    self.repo,
                    REPO_LABELS_QUERY,
                    json!({ "owner": slug.owner(), "name": slug.name(), "after": paging.after }),
                )
                .await?;
            let labels = data.pointer("/repository/labels").ok_or_else(|| {
                ForemandError::Plan(
                    "GitHub GraphQL labels response missing repository.labels".into(),
                )
            })?;
            if labels.is_null() {
                return Err(ForemandError::NotFound {
                    entity: "repo",
                    key: self.repo.to_owned(),
                });
            }
            let page = LabelsPage::deserialize(labels).unwrap_or_default();
            let nodes = page.nodes.ok_or_else(|| {
                ForemandError::Plan("GitHub GraphQL labels response missing nodes array".into())
            })?;
            names
                .extend(decode_items::<Label>(&nodes).map(|label| label.name.to_ascii_lowercase()));
            if !paging.advance(page.page_info, "GitHub labels")? {
                return Ok(names);
            }
        }
        Err(ForemandError::Plan(format!(
            "GitHub labels pagination exceeded maximum {MAX_GRAPHQL_PAGES} pages"
        )))
    }

    pub(crate) async fn create_repo_label(
        &self,
        name: &str,
        color: &str,
        description: &str,
    ) -> ForemandResult<()> {
        self.write(
            WriteMethod::Post,
            "labels",
            Some(json!({
                "name": name, "color": color, "description": description
            })),
        )
        .await?;
        Ok(())
    }

    async fn project_page(&self, number: i32, after: Option<&str>) -> ForemandResult<ProjectPage> {
        let slug = self.slug()?;
        let data = self
            .writer
            .graphql_query(
                self.repo,
                PROJECT_BOARD_QUERY,
                json!({ "owner": slug.owner(), "number": number, "after": after }),
            )
            .await?;
        let node = data
            .pointer("/repositoryOwner/projectV2")
            .filter(|node| !node.is_null())
            .ok_or_else(|| ForemandError::NotFound {
                entity: "project",
                key: format!("{}/{number}", slug.owner()),
            })?;
        let page = ProjectPage::deserialize(node).unwrap_or_default();
        if page.id.is_empty() {
            return Err(ForemandError::Plan(
                "projectV2 response missing non-empty id".into(),
            ));
        }
        if page.field.id.is_empty() {
            return Err(ForemandError::Plan(
                "projectV2 response missing Status single-select field".into(),
            ));
        }
        Ok(page)
    }

    pub(crate) async fn project_board(&self, number: u64) -> ForemandResult<ProjectBoard> {
        let number = i32::try_from(number).map_err(|_| {
            ForemandError::InvalidParams("project number out of GraphQL Int range".into())
        })?;
        let mut page = self.project_page(number, None).await?;
        let mut board = ProjectBoard {
            id: page.id.clone(),
            field_id: page.field.id.clone(),
            options: parse_status_options(page.field.options.take())?,
            items: Vec::new(),
        };
        let mut paging = Pagination::default();
        for index in 1..=MAX_GRAPHQL_PAGES {
            if page.id != board.id || page.field.id != board.field_id {
                return Err(ForemandError::Conflict(
                    "projectV2 board changed during pagination".into(),
                ));
            }
            board.items.extend(
                decode_items::<ProjectItemNode>(&page.items.nodes)
                    .filter_map(|node| node.into_item(self.repo)),
            );
            if !paging.advance(page.items.page_info, "projectV2")? {
                if let Some(missing) = BOARD_STATUSES
                    .into_iter()
                    .find(|s| !board.options.contains_key(s))
                {
                    return Err(ForemandError::Plan(format!(
                        "projectV2 Status field is missing required option {:?}",
                        missing.display_name()
                    )));
                }
                return Ok(board);
            }
            if index < MAX_GRAPHQL_PAGES {
                page = self.project_page(number, paging.after.as_deref()).await?;
            } else {
                break;
            }
        }
        Err(ForemandError::Plan(format!(
            "projectV2 pagination exceeded maximum {MAX_GRAPHQL_PAGES} pages"
        )))
    }

    pub(crate) async fn add_project_item(
        &self,
        board: &ProjectBoard,
        issue: u64,
    ) -> ForemandResult<String> {
        let issue_number = i64::try_from(issue)
            .map_err(|_| ForemandError::InvalidParams("issue number out of range".into()))?;
        let slug = self.slug()?;
        let data = self
            .writer
            .graphql_query(
                self.repo,
                ISSUE_NODE_ID_QUERY,
                json!({ "owner": slug.owner(), "name": slug.name(), "number": issue_number }),
            )
            .await?;
        let content_id = response_at::<String>(&data, "/repository/issue/id")
            .filter(|id| !id.is_empty())
            .ok_or_else(|| {
                ForemandError::Plan(format!(
                    "issue #{issue} node id missing from GraphQL response"
                ))
            })?;
        let added = self
            .writer
            .graphql_mutation(
                self.repo,
                ADD_PROJECT_ITEM_MUTATION,
                json!({ "projectId": board.id, "contentId": content_id }),
            )
            .await?;
        response_at::<String>(&added, "/addProjectV2ItemById/item/id")
            .filter(|id| !id.is_empty())
            .ok_or_else(|| {
                ForemandError::Plan("addProjectV2ItemById did not confirm item id".into())
            })
    }

    pub(crate) async fn set_project_status(
        &self,
        board: &ProjectBoard,
        item_id: &str,
        status: ProjectBoardStatus,
    ) -> ForemandResult<()> {
        let data = self.writer.graphql_mutation(self.repo, SET_PROJECT_STATUS_MUTATION, json!({
            "projectId": board.id, "itemId": item_id, "fieldId": board.field_id, "optionId": board.option_id(status)
        })).await?;
        let confirmed =
            response_at::<String>(&data, "/updateProjectV2ItemFieldValue/projectV2Item/id");
        if confirmed.as_deref() != Some(item_id) {
            return Err(ForemandError::Plan(
                "updateProjectV2ItemFieldValue did not confirm target item id".into(),
            ));
        }
        Ok(())
    }
}
