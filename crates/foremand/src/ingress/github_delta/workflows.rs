use foreman_contract::health::WorkflowFile;
use foreman_git::RepoSlug;
use foreman_github::RequestOptions;
use serde::Deserialize;
use serde_json::json;

use crate::error::{ForemandError, ForemandResult};

use super::{GitHubDeltaClient, sync_sha};

const WORKFLOWS_DIR: &str = ".github/workflows";
const WORKFLOW_FILES: &str = r"
    query ForemanWorkflowFiles($owner: String!, $repo: String!, $dir: String!) {
        repository(owner: $owner, name: $repo) {
            object(expression: $dir) {
                ... on Tree { entries { name type object { ... on Blob { text isTruncated } } } }
            }
        }
    }
";

#[derive(Deserialize)]
struct WorkflowsResponse {
    repository: WorkflowsRepository,
}

#[derive(Deserialize)]
struct WorkflowsRepository {
    object: Option<WorkflowsTree>,
}

#[derive(Deserialize)]
struct WorkflowsTree {
    #[serde(default)]
    entries: Vec<WorkflowEntry>,
}

#[derive(Deserialize)]
struct WorkflowEntry {
    name: String,
    #[serde(rename = "type")]
    kind: String,
    object: Option<WorkflowBlob>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkflowBlob {
    text: Option<String>,
    #[serde(default)]
    is_truncated: bool,
}

impl WorkflowEntry {
    fn is_workflow(&self) -> bool {
        let extension = self.name.rsplit_once('.').map(|(_, extension)| extension);
        self.kind == "blob" && matches!(extension, Some("yml" | "yaml"))
    }

    fn into_file(self) -> ForemandResult<WorkflowFile> {
        let path = format!("{WORKFLOWS_DIR}/{}", self.name);
        let blob = self.object.filter(|blob| !blob.is_truncated);
        let Some(text) = blob.and_then(|blob| blob.text) else {
            return Err(ForemandError::InvalidParams(format!(
                "GitHub returned incomplete text for {path}"
            )));
        };
        Ok(WorkflowFile { path, text })
    }
}

impl GitHubDeltaClient {
    pub(super) async fn read_workflow_files(
        &self,
        repo: &RepoSlug,
        commit: &str,
    ) -> ForemandResult<Vec<WorkflowFile>> {
        let commit = sync_sha(commit, "workflow commit")?;
        let variables = json!({
            "owner": repo.owner(), "repo": repo.name(), "dir": format!("{commit}:{WORKFLOWS_DIR}"),
        });
        let response: WorkflowsResponse = self
            .tokens
            .request(repo, &self.client, |token| {
                let variables = &variables;
                async move {
                    self.client
                        .graphql(&token, WORKFLOW_FILES, variables, RequestOptions::default())
                        .await
                }
            })
            .await?;
        let entries = response.repository.object.map(|tree| tree.entries);
        entries
            .unwrap_or_default()
            .into_iter()
            .filter(WorkflowEntry::is_workflow)
            .map(WorkflowEntry::into_file)
            .collect()
    }
}
