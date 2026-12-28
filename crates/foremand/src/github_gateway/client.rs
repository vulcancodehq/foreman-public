use std::sync::Arc;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use foreman_git::RepoSlug;
use foreman_github::{GitHubClient, PaginatedGetRequest, RequestOptions};
use foreman_runtime::BoxFuture;
use secrecy::SecretString;
use serde_json::Value;

use crate::ControlPlaneTokenProvider;
use crate::error::{ForemandError, ForemandResult};

const REST_PAGE_SIZE: usize = 100;
const MAX_REST_PAGES: usize = 200;

/// HTTP mutation verb accepted by [`TrackerWriteClient::rest_json`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteMethod {
    Post,
    Patch,
    Put,
    Delete,
}

#[derive(Clone, Copy)]
enum RestWrite<'a> {
    Post(Option<&'a Value>),
    Patch(Option<&'a Value>),
    Put(Option<&'a Value>),
    Delete,
}

/// Outbound GitHub tracker read/write seam injected onto [`crate::DaemonCore`].
pub trait TrackerWriteClient: Send + Sync {
    fn foreman_app_id(&self) -> Option<u64> {
        None
    }

    fn reviewer_app_id(&self) -> Option<u64> {
        None
    }

    /// Reads a repo-scoped GitHub API path with an optional query string.
    fn rest_get<'a>(&'a self, repo: &'a str, path: &'a str)
    -> BoxFuture<'a, ForemandResult<Value>>;

    /// Reads a repo-scoped Git blob within a byte limit.
    fn rest_get_blob<'a>(
        &'a self,
        repo: &'a str,
        path: &'a str,
        max_bytes: usize,
    ) -> BoxFuture<'a, ForemandResult<Option<Vec<u8>>>> {
        Box::pin(async move {
            let data = self.rest_get(repo, path).await?;
            Ok(decode_blob(&data, path, max_bytes))
        })
    }

    /// Reads all pages of a JSON array, or fails if the page limit is reached.
    fn rest_get_paginated<'a>(
        &'a self,
        repo: &'a str,
        path: &'a str,
    ) -> BoxFuture<'a, ForemandResult<Vec<Value>>> {
        Box::pin(async move {
            Ok(match self.rest_get(repo, path).await? {
                Value::Array(items) => items,
                _ => Vec::new(),
            })
        })
    }

    /// Reads all pages of a list nested under `field` in a JSON response.
    fn rest_get_paginated_envelope<'a>(
        &'a self,
        repo: &'a str,
        path: &'a str,
        field: &'a str,
    ) -> BoxFuture<'a, ForemandResult<Vec<Value>>> {
        Box::pin(async move {
            complete_envelope(envelope_items(self.rest_get(repo, path).await?, field))
        })
    }

    /// Issues a governed REST write against GitHub (`POST`, `PATCH`, `PUT`, `DELETE`),
    /// returning the decoded JSON response (or [`Value::Null`] for `204 No Content`).
    fn rest_json<'a>(
        &'a self,
        repo: &'a str,
        method: WriteMethod,
        path: &'a str,
        body: Option<Value>,
    ) -> BoxFuture<'a, ForemandResult<Value>>;

    /// Issues a governed GraphQL read query against GitHub, returning the decoded `data` payload.
    fn graphql_query<'a>(
        &'a self,
        repo: &'a str,
        query: &'a str,
        variables: Value,
    ) -> BoxFuture<'a, ForemandResult<Value>>;

    /// Issues a governed GraphQL mutation against GitHub, returning the decoded `data` payload.
    fn graphql_mutation<'a>(
        &'a self,
        repo: &'a str,
        query: &'a str,
        variables: Value,
    ) -> BoxFuture<'a, ForemandResult<Value>>;
}

/// Shares the syncer's [`GitHubClient`] pool and governor and acquires credentials per repo.
pub struct GitHubTrackerWriteClient {
    client: Arc<GitHubClient>,
    tokens: Arc<ControlPlaneTokenProvider>,
}

impl GitHubTrackerWriteClient {
    pub fn new(client: Arc<GitHubClient>, token: SecretString) -> Self {
        Self::with_token_provider(
            client,
            Arc::new(ControlPlaneTokenProvider::static_token(token)),
        )
    }

    pub fn with_token_provider(
        client: Arc<GitHubClient>,
        tokens: Arc<ControlPlaneTokenProvider>,
    ) -> Self {
        Self { client, tokens }
    }

    pub fn github_client(&self) -> &Arc<GitHubClient> {
        &self.client
    }
}

fn validate_repo_scoped_api_path(slug: &RepoSlug, path: &str) -> ForemandResult<()> {
    let Some(rest) = path.strip_prefix('/') else {
        return Err(ForemandError::InvalidParams(
            "tracker write path must start with '/'".to_owned(),
        ));
    };
    if path.contains('?') || contains_forbidden_url_chars(path) {
        return Err(ForemandError::InvalidParams(
            "tracker write path contains forbidden control, whitespace, query, or fragment characters".to_owned(),
        ));
    }
    let segments: Vec<&str> = rest.split('/').collect();
    for seg in &segments {
        if seg.is_empty() || *seg == "." || *seg == ".." {
            return Err(ForemandError::InvalidParams(
                "tracker write path contains empty or dot traversal segment".to_owned(),
            ));
        }
        let lower = seg.to_ascii_lowercase();
        if lower.contains("%2e") || lower.contains("%2f") || lower.contains("%5c") {
            return Err(ForemandError::InvalidParams(
                "tracker write path contains encoded traversal or separator sequence".to_owned(),
            ));
        }
    }
    if segments.len() < 4
        || segments[0] != "repos"
        || !segments[1].eq_ignore_ascii_case(slug.owner())
        || !segments[2].eq_ignore_ascii_case(slug.name())
    {
        return Err(ForemandError::InvalidParams(format!(
            "tracker write path must target /repos/{}/<endpoint>",
            slug.as_str()
        )));
    }
    Ok(())
}

fn validate_read_path(slug: &RepoSlug, target: &str) -> ForemandResult<()> {
    let Some((path, query)) = target.split_once('?') else {
        return validate_repo_scoped_api_path(slug, target);
    };
    validate_repo_scoped_api_path(slug, path)?;
    if query.is_empty() || query.contains('?') || contains_forbidden_url_chars(query) {
        return Err(ForemandError::InvalidParams(
            "tracker read query must be nonempty and contain no extra query separators, control, whitespace, backslash, or fragment characters".to_owned(),
        ));
    }
    Ok(())
}

fn contains_forbidden_url_chars(text: &str) -> bool {
    text.chars()
        .any(|c| c.is_ascii_control() || c.is_whitespace() || matches!(c, '\\' | '#'))
}

fn envelope_items(page: Value, field: &str) -> Vec<Result<Value, String>> {
    if let Value::Object(mut fields) = page
        && let Some(Value::Array(items)) = fields.remove(field)
    {
        items.into_iter().map(Ok).collect()
    } else {
        vec![Err(format!(
            "GitHub REST response is missing the `{field}` array"
        ))]
    }
}

fn complete_envelope(items: Vec<Result<Value, String>>) -> ForemandResult<Vec<Value>> {
    items
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .map_err(ForemandError::Plan)
}

fn complete_pages<T>((items, truncated): (Vec<T>, bool)) -> ForemandResult<Vec<T>> {
    if truncated {
        return Err(ForemandError::Plan(format!(
            "GitHub REST pagination exceeded maximum {MAX_REST_PAGES} pages"
        )));
    }
    Ok(items)
}

fn decode_blob(data: &Value, path: &str, max_bytes: usize) -> Option<Vec<u8>> {
    let (_, oid) = path.rsplit_once('/')?;
    let size = usize::try_from(data["size"].as_u64()?).ok()?;
    if data["encoding"] != "base64" || data["sha"] != oid || size > max_bytes {
        return None;
    }
    let encoded: Vec<_> = data["content"]
        .as_str()?
        .bytes()
        .filter(|byte| !matches!(byte, b'\r' | b'\n'))
        .take(size.div_ceil(3) * 4 + 1)
        .collect();
    STANDARD
        .decode(encoded)
        .ok()
        .filter(|bytes| bytes.len() == size)
}

impl TrackerWriteClient for GitHubTrackerWriteClient {
    fn foreman_app_id(&self) -> Option<u64> {
        self.tokens.foreman_app_id()
    }

    fn reviewer_app_id(&self) -> Option<u64> {
        self.tokens.reviewer_app_id()
    }

    fn rest_get<'a>(
        &'a self,
        repo: &'a str,
        path: &'a str,
    ) -> BoxFuture<'a, ForemandResult<Value>> {
        Box::pin(async move {
            let slug = RepoSlug::parse(repo)?.canonical();
            validate_read_path(&slug, path)?;
            self.tokens
                .request(&slug, &self.client, |token| async move {
                    self.client
                        .get(&token, path, RequestOptions::default())
                        .await
                })
                .await
        })
    }

    fn rest_get_blob<'a>(
        &'a self,
        repo: &'a str,
        path: &'a str,
        max_bytes: usize,
    ) -> BoxFuture<'a, ForemandResult<Option<Vec<u8>>>> {
        Box::pin(async move {
            let slug = RepoSlug::parse(repo)?.canonical();
            validate_read_path(&slug, path)?;
            self.tokens
                .request(&slug, &self.client, |token| async move {
                    self.client
                        .get_git_blob(&token, path, max_bytes, RequestOptions::default())
                        .await
                })
                .await
        })
    }

    fn rest_get_paginated<'a>(
        &'a self,
        repo: &'a str,
        path: &'a str,
    ) -> BoxFuture<'a, ForemandResult<Vec<Value>>> {
        Box::pin(async move {
            let slug = RepoSlug::parse(repo)?.canonical();
            validate_read_path(&slug, path)?;
            let pages = self
                .tokens
                .request(&slug, &self.client, |token| async move {
                    self.client
                        .get_paginated::<Value>(
                            &token,
                            PaginatedGetRequest {
                                base_path: path,
                                per_page: REST_PAGE_SIZE,
                                max_pages: MAX_REST_PAGES,
                                options: RequestOptions::default(),
                            },
                        )
                        .await
                })
                .await?;
            complete_pages(pages)
        })
    }

    fn rest_get_paginated_envelope<'a>(
        &'a self,
        repo: &'a str,
        path: &'a str,
        field: &'a str,
    ) -> BoxFuture<'a, ForemandResult<Vec<Value>>> {
        Box::pin(async move {
            let slug = RepoSlug::parse(repo)?.canonical();
            validate_read_path(&slug, path)?;
            let pages = self
                .tokens
                .request(&slug, &self.client, |token| async move {
                    self.client
                        .get_paginated_envelope::<Value, Result<Value, String>, _>(
                            &token,
                            PaginatedGetRequest {
                                base_path: path,
                                per_page: REST_PAGE_SIZE,
                                max_pages: MAX_REST_PAGES,
                                options: RequestOptions::default(),
                            },
                            |page| envelope_items(page, field),
                        )
                        .await
                })
                .await?;
            complete_envelope(complete_pages(pages)?)
        })
    }

    fn rest_json<'a>(
        &'a self,
        repo: &'a str,
        method: WriteMethod,
        path: &'a str,
        body: Option<Value>,
    ) -> BoxFuture<'a, ForemandResult<Value>> {
        Box::pin(async move {
            let slug = RepoSlug::parse(repo)?.canonical();
            validate_repo_scoped_api_path(&slug, path)?;
            let write = match (method, body.as_ref()) {
                (WriteMethod::Post, payload) => RestWrite::Post(payload),
                (WriteMethod::Patch, payload) => RestWrite::Patch(payload),
                (WriteMethod::Put, payload) => RestWrite::Put(payload),
                (WriteMethod::Delete, None) => RestWrite::Delete,
                (WriteMethod::Delete, Some(_)) => {
                    return Err(ForemandError::InvalidParams(
                        "DELETE tracker write does not accept a request body".to_owned(),
                    ));
                }
            };
            self.tokens
                .request(&slug, &self.client, |token| async move {
                    let opts = RequestOptions::default();
                    match write {
                        RestWrite::Post(Some(payload)) => {
                            self.client.post(&token, path, payload, opts).await
                        }
                        RestWrite::Post(None) => self.client.post_empty(&token, path, opts).await,
                        RestWrite::Patch(Some(payload)) => {
                            self.client.patch(&token, path, payload, opts).await
                        }
                        RestWrite::Patch(None) => {
                            self.client
                                .patch(&token, path, &serde_json::json!({}), opts)
                                .await
                        }
                        RestWrite::Put(Some(payload)) => {
                            self.client.put(&token, path, payload, opts).await
                        }
                        RestWrite::Put(None) => self
                            .client
                            .put_empty(&token, path, opts)
                            .await
                            .map(|()| Value::Null),
                        RestWrite::Delete => self.client.delete_json(&token, path, opts).await,
                    }
                })
                .await
        })
    }

    fn graphql_query<'a>(
        &'a self,
        repo: &'a str,
        query: &'a str,
        variables: Value,
    ) -> BoxFuture<'a, ForemandResult<Value>> {
        Box::pin(async move {
            let slug = RepoSlug::parse(repo)?;
            if query.trim().is_empty() {
                return Err(ForemandError::InvalidParams(
                    "graphql query must not be empty".to_owned(),
                ));
            }
            let variables = &variables;
            self.tokens
                .request(&slug, &self.client, |token| async move {
                    self.client
                        .graphql(&token, query, variables, RequestOptions::default())
                        .await
                })
                .await
        })
    }

    fn graphql_mutation<'a>(
        &'a self,
        repo: &'a str,
        query: &'a str,
        variables: Value,
    ) -> BoxFuture<'a, ForemandResult<Value>> {
        Box::pin(async move {
            let slug = RepoSlug::parse(repo)?;
            if query.trim().is_empty() {
                return Err(ForemandError::InvalidParams(
                    "graphql mutation query must not be empty".to_owned(),
                ));
            }
            let variables = &variables;
            self.tokens
                .request(&slug, &self.client, |token| async move {
                    self.client
                        .graphql_mutation(&token, query, variables, RequestOptions::default())
                        .await
                })
                .await
        })
    }
}

#[cfg(test)]
#[test]
fn truncated_pagination_returns_a_planning_error() {
    let result = complete_pages((vec![Value::from(1)], true));
    assert!(matches!(result, Err(ForemandError::Plan(_))));
}
