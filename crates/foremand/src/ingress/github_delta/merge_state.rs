use foreman_git::RepoSlug;
use foreman_github::RequestOptions;
use serde::Deserialize;
use serde_json::json;

use crate::error::{ForemandError, ForemandResult};

use super::{GitHubDeltaClient, MAX_SYNC_PAGES};
use crate::ingress::DeltaPullMergeState;

const OPEN_PR_MERGE_STATES: &str = r"
    query ForemanOpenPullMergeStates($owner: String!, $repo: String!, $page: Int!, $after: String) {
        repository(owner: $owner, name: $repo) {
            pullRequests(states: OPEN, first: $page, after: $after) {
                nodes { number headRefOid baseRefOid mergeStateStatus }
                pageInfo { endCursor hasNextPage }
            }
        }
    }
";

#[derive(Deserialize)]
struct MergeStateResponse {
    repository: MergeStateRepository,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MergeStateRepository {
    pull_requests: MergeStatePage,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MergeStatePage {
    nodes: Vec<MergeStateNode>,
    page_info: PageInfo,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageInfo {
    end_cursor: Option<String>,
    has_next_page: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MergeStateNode {
    number: u64,
    head_ref_oid: String,
    base_ref_oid: String,
    merge_state_status: String,
}

impl From<MergeStateNode> for DeltaPullMergeState {
    fn from(node: MergeStateNode) -> Self {
        Self {
            number: node.number,
            head_sha: node.head_ref_oid,
            base_sha: node.base_ref_oid,
            status: node.merge_state_status,
        }
    }
}

impl GitHubDeltaClient {
    pub(super) async fn read_pull_merge_states(
        &self,
        repo: &RepoSlug,
    ) -> ForemandResult<Vec<DeltaPullMergeState>> {
        let mut states = Vec::new();
        let mut cursor = None;
        for _ in 0..MAX_SYNC_PAGES {
            let variables = json!({
                "owner": repo.owner(), "repo": repo.name(),
                "page": self.page_size, "after": cursor,
            });
            let response: MergeStateResponse = self
                .tokens
                .request(repo, &self.client, |token| {
                    let variables = &variables;
                    async move {
                        self.client
                            .graphql(
                                &token,
                                OPEN_PR_MERGE_STATES,
                                variables,
                                RequestOptions::default(),
                            )
                            .await
                    }
                })
                .await?;
            let page = response.repository.pull_requests;
            states.extend(page.nodes.into_iter().map(DeltaPullMergeState::from));
            if !page.page_info.has_next_page {
                return Ok(states);
            }
            if page.page_info.end_cursor.is_none() || page.page_info.end_cursor == cursor {
                break;
            }
            cursor = page.page_info.end_cursor;
        }
        Err(ForemandError::InvalidParams(
            "incomplete open PR merge-state pagination".into(),
        ))
    }
}
