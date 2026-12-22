//! Verified signed commit publisher via GitHub GraphQL `createCommitOnBranch`.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use secrecy::SecretString;
use serde::{Deserialize, Serialize};

use crate::client::{GitHubClient, RequestOptions};
use crate::error::{GitHubError, GraphQlErrorItem, Result};
use crate::governor::{Priority, RateLimitBucket};

const CREATE_COMMIT_ON_BRANCH_MUTATION: &str = r#"
mutation CreateCommitOnBranch($input: CreateCommitOnBranchInput!) {
  createCommitOnBranch(input: $input) {
    commit {
      oid
    }
  }
}
"#;

/// A file addition or update included in [`CreateCommitInput`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileAddition {
    pub path: String,
    pub contents: Vec<u8>,
}

impl FileAddition {
    /// Creates a [`FileAddition`] from a path and raw bytes.
    pub fn new(path: impl Into<String>, contents: impl Into<Vec<u8>>) -> Self {
        Self {
            path: path.into(),
            contents: contents.into(),
        }
    }

    /// Creates a [`FileAddition`] from a path and UTF-8 string contents.
    pub fn from_utf8(path: impl Into<String>, contents: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            contents: contents.into().into_bytes(),
        }
    }
}

/// Input parameters for GitHub's GraphQL `createCommitOnBranch` mutation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateCommitInput {
    /// Repository in `"owner/repo"` format.
    pub repo: String,
    /// Target branch name (without `refs/heads/`).
    pub branch: String,
    /// Expected current commit OID of `branch` (optimistic concurrency guard).
    pub expected_head_oid: String,
    /// First line of the commit message.
    pub headline: String,
    /// Optional extended commit message body.
    pub body: Option<String>,
    /// Files to add or update (base64-encoded automatically).
    pub additions: Vec<FileAddition>,
    /// Repository-relative file paths to delete.
    pub deletions: Vec<String>,
}

#[derive(Serialize)]
struct MutationVariables {
    input: GqlCreateCommitOnBranchInput,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GqlCreateCommitOnBranchInput {
    branch: GqlCommittableBranch,
    message: GqlCommitMessage,
    expected_head_oid: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    file_changes: Option<GqlFileChanges>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GqlCommittableBranch {
    repository_name_with_owner: String,
    branch_name: String,
}

#[derive(Serialize)]
struct GqlCommitMessage {
    headline: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    body: Option<String>,
}

#[derive(Serialize)]
struct GqlFileChanges {
    #[serde(skip_serializing_if = "Option::is_none")]
    additions: Option<Vec<GqlFileAddition>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    deletions: Option<Vec<GqlFileDeletion>>,
}

#[derive(Serialize)]
struct GqlFileAddition {
    path: String,
    contents: String,
}

#[derive(Serialize)]
struct GqlFileDeletion {
    path: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateCommitResponseData {
    create_commit_on_branch: Option<CreateCommitPayload>,
}

#[derive(Deserialize)]
struct CreateCommitPayload {
    commit: Option<CreatedCommit>,
}

#[derive(Deserialize)]
struct CreatedCommit {
    oid: String,
}

/// Publishes a GitHub-verified signed commit on `input.branch` in a single HTTP/2 GraphQL
/// round-trip and returns the newly created commit OID.
///
/// Maps stale `expectedHeadOid` GraphQL errors to [`GitHubError::HeadOidMismatch`].
pub async fn create_commit_on_branch(
    client: &GitHubClient,
    token: &SecretString,
    input: &CreateCommitInput,
) -> Result<String> {
    create_commit_on_branch_with_priority(client, token, input, Priority::Normal).await
}

/// Same as [`create_commit_on_branch`], with an explicit [`Priority`] lane.
pub async fn create_commit_on_branch_with_priority(
    client: &GitHubClient,
    token: &SecretString,
    input: &CreateCommitInput,
    priority: Priority,
) -> Result<String> {
    create_commit_on_branch_with_options(
        client,
        token,
        input,
        RequestOptions::with_priority(priority),
    )
    .await
}

/// Same as [`create_commit_on_branch`], with explicit [`RequestOptions`].
pub async fn create_commit_on_branch_with_options(
    client: &GitHubClient,
    token: &SecretString,
    input: &CreateCommitInput,
    mut opts: RequestOptions,
) -> Result<String> {
    let additions = if input.additions.is_empty() {
        None
    } else {
        Some(
            input
                .additions
                .iter()
                .map(|file| GqlFileAddition {
                    path: file.path.clone(),
                    contents: BASE64_STANDARD.encode(&file.contents),
                })
                .collect(),
        )
    };

    let deletions = if input.deletions.is_empty() {
        None
    } else {
        Some(
            input
                .deletions
                .iter()
                .map(|path| GqlFileDeletion { path: path.clone() })
                .collect(),
        )
    };

    let file_changes = if additions.is_none() && deletions.is_none() {
        None
    } else {
        Some(GqlFileChanges {
            additions,
            deletions,
        })
    };

    let variables = MutationVariables {
        input: GqlCreateCommitOnBranchInput {
            branch: GqlCommittableBranch {
                repository_name_with_owner: input.repo.clone(),
                branch_name: input.branch.clone(),
            },
            message: GqlCommitMessage {
                headline: input.headline.clone(),
                body: input.body.clone(),
            },
            expected_head_oid: input.expected_head_oid.clone(),
            file_changes,
        },
    };

    if opts.bucket.is_none() {
        opts.bucket = Some(RateLimitBucket::Graphql);
    }

    let data: CreateCommitResponseData = match client
        .graphql_mutation(token, CREATE_COMMIT_ON_BRANCH_MUTATION, &variables, opts)
        .await
    {
        Ok(data) => data,
        Err(GitHubError::GraphQl { errors }) => {
            if let Some(mismatch_msg) = find_head_oid_mismatch(&errors) {
                return Err(GitHubError::HeadOidMismatch {
                    repo: input.repo.clone(),
                    branch: input.branch.clone(),
                    expected_head_oid: input.expected_head_oid.clone(),
                    message: mismatch_msg,
                });
            }
            return Err(GitHubError::GraphQl { errors });
        }
        Err(other) => return Err(other),
    };

    let oid = data
        .create_commit_on_branch
        .and_then(|payload| payload.commit)
        .map(|commit| commit.oid)
        .filter(|oid| !oid.is_empty())
        .ok_or(GitHubError::GraphQlEmptyData)?;

    Ok(oid)
}

fn find_head_oid_mismatch(errors: &[GraphQlErrorItem]) -> Option<String> {
    for err in errors {
        let lower = err.message.to_ascii_lowercase();
        let is_mismatch = lower.contains("expectedheadoid")
            || lower.contains("expected branch to point to")
            || (lower.contains("expected") && lower.contains("is at"))
            || (lower.contains("head") && lower.contains("stale"))
            || (lower.contains("oid") && lower.contains("does not match"));
        if is_mismatch {
            return Some(err.message.clone());
        }
    }
    None
}
