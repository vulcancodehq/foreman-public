mod client;
mod issues;
mod projects;
mod pulls;

use foreman_git::RepoSlug;
use foreman_github::GitHubError;
use serde::{Deserialize, Deserializer, de::DeserializeOwned};
use serde_json::{Value, json};

use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};

pub use client::{GitHubTrackerWriteClient, TrackerWriteClient, WriteMethod};
pub(crate) use issues::{LiveIssue, LiveSubIssue, NewIssue, plan_remove_label_op};
pub(crate) use projects::{ProjectItem, is_label_already_exists};
pub(crate) use pulls::{ChangedFile, CheckRun, Disarm, DisarmState, LivePull, PullWrite};

pub(crate) struct GitHubGateway<'a> {
    writer: &'a dyn TrackerWriteClient,
    repo: &'a str,
}

enum NumberedItem {
    Issue,
    PullRequest,
}

impl<'a> GitHubGateway<'a> {
    pub(crate) fn new(writer: &'a dyn TrackerWriteClient, repo: &'a str) -> Self {
        Self { writer, repo }
    }

    pub(crate) fn repo(&self) -> &str {
        self.repo
    }

    pub(crate) fn foreman_app_id(&self) -> ForemandResult<u64> {
        self.writer
            .foreman_app_id()
            .filter(|id| *id != 0)
            .ok_or_else(|| {
                ForemandError::Plan("configured PR checks require Foreman App credentials".into())
            })
    }

    pub(crate) fn for_repo(core: &'a DaemonCore, repo: &'a str) -> ForemandResult<Self> {
        let writer = core
            .tracker_write()
            .ok_or_else(|| ForemandError::InvalidConfig {
                reason: "tracker write client is not configured on foremand".to_owned(),
            })?;
        Ok(Self::new(writer.as_ref(), repo))
    }

    fn slug(&self) -> ForemandResult<RepoSlug> {
        Ok(RepoSlug::parse(self.repo)?.canonical())
    }

    fn rest_path(&self, endpoint: &str) -> ForemandResult<String> {
        Ok(format!("/repos/{}/{endpoint}", self.slug()?.as_str()))
    }

    async fn write(
        &self,
        method: WriteMethod,
        endpoint: &str,
        body: Option<Value>,
    ) -> ForemandResult<Value> {
        self.writer
            .rest_json(self.repo, method, &self.rest_path(endpoint)?, body)
            .await
    }

    pub(crate) async fn repo_query(
        &self,
        query: &str,
        mut variables: Value,
    ) -> ForemandResult<Value> {
        let slug = self.slug()?;
        variables["owner"] = json!(slug.owner());
        variables["repo"] = json!(slug.name());
        self.writer.graphql_query(self.repo, query, variables).await
    }

    pub(crate) async fn git_blob(
        &self,
        oid: &str,
        max_bytes: usize,
    ) -> ForemandResult<Option<Vec<u8>>> {
        let endpoint = self.rest_path(&format!("git/blobs/{oid}"))?;
        self.writer
            .rest_get_blob(self.repo, &endpoint, max_bytes)
            .await
    }

    async fn repo_number_query(
        &self,
        query: &str,
        number: u64,
        item: NumberedItem,
    ) -> ForemandResult<Value> {
        let (field, entity) = match item {
            NumberedItem::Issue => ("issue", "issue"),
            NumberedItem::PullRequest => ("pullRequest", "pull_request"),
        };
        match self.repo_query(query, json!({ "number": number })).await {
            Err(ForemandError::GitHub(GitHubError::GraphQl { ref errors }))
                if !errors.is_empty()
                    && errors.iter().all(|error| {
                        error.error_type.as_deref() == Some("NOT_FOUND")
                            && matches!(
                                error.path.as_deref(),
                                Some([repo, item]) if repo == "repository" && item == field
                            )
                    }) =>
            {
                Err(self.not_found(entity, number))
            }
            result => result,
        }
    }

    fn not_found(&self, entity: &'static str, number: u64) -> ForemandError {
        ForemandError::NotFound {
            entity,
            key: format!("{}#{number}", self.repo),
        }
    }

    async fn confirm_mutation(
        &self,
        query: &str,
        variables: Value,
        op: &str,
        node: &str,
    ) -> ForemandResult<()> {
        self.mutate_node(query, variables, op, node).await.map(drop)
    }

    async fn mutate_node(
        &self,
        query: &str,
        variables: Value,
        op: &str,
        node: &str,
    ) -> ForemandResult<Value> {
        let mut data = self
            .writer
            .graphql_mutation(self.repo, query, variables)
            .await?;
        let pointer = format!("/{op}/{node}");
        data.pointer_mut(&pointer)
            .map(Value::take)
            .filter(|node| node["id"].as_str().is_some_and(|id| !id.trim().is_empty()))
            .ok_or_else(|| {
                ForemandError::Plan(format!(
                    "GitHub {op} mutation returned empty or null id at {pointer}/id"
                ))
            })
    }
}

fn response_at<T: DeserializeOwned>(data: &Value, pointer: &str) -> Option<T> {
    T::deserialize(data.pointer(pointer)?).ok()
}

fn default_if_invalid<'de, D: Deserializer<'de>, T: DeserializeOwned + Default>(
    deserializer: D,
) -> Result<T, D::Error> {
    Ok(serde_json::from_value(Value::deserialize(deserializer)?).unwrap_or_default())
}

fn decode_items<T: DeserializeOwned>(items: &[Value]) -> impl Iterator<Item = T> {
    items.iter().filter_map(|value| T::deserialize(value).ok())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IssueReference {
    number: u64,
    #[serde(default, deserialize_with = "default_if_invalid")]
    repository: Option<RepositoryName>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RepositoryName {
    name_with_owner: String,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Connection {
    #[serde(deserialize_with = "default_if_invalid")]
    nodes: Vec<Value>,
    #[serde(deserialize_with = "default_if_invalid")]
    page_info: PageInfo,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct PageInfo {
    #[serde(deserialize_with = "default_if_invalid")]
    has_next_page: bool,
    #[serde(deserialize_with = "default_if_invalid")]
    end_cursor: Option<String>,
}

#[cfg(test)]
fn assert_graphql_documents(documents: &[&str]) {
    for &document in documents {
        let document = document.trim();
        let operation = document
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .next();
        assert!(
            matches!(operation, Some("query" | "mutation")),
            "{document}"
        );

        let mut chars = document.chars();
        let mut delimiters = Vec::new();
        let mut in_string = false;
        let mut has_selection = false;
        while let Some(ch) = chars.next() {
            match (ch, in_string) {
                ('"', _) => in_string = !in_string,
                ('\\', true) => {
                    assert!(chars.next().is_some(), "{document}");
                }
                (_, true) => {}
                ('{', false) => {
                    if delimiters.is_empty() {
                        assert!(!chars.as_str().trim_start().starts_with('}'), "{document}");
                        has_selection = true;
                    }
                    delimiters.push('}');
                }
                ('(', false) => delimiters.push(')'),
                ('[', false) => delimiters.push(']'),
                ('}' | ')' | ']', false) => assert_eq!(delimiters.pop(), Some(ch), "{document}"),
                _ => {}
            }
        }
        assert!(
            has_selection && delimiters.is_empty() && !in_string,
            "{document}"
        );
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use foreman_contract::config::MergeMethod;
    use foreman_github::{GitHubClient, GitHubError, GovernorConfig};
    use wiremock::matchers::{body_json, header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    const REPO: &str = "acme/app";
    const TOKEN: &str = "secret-tok";

    fn tracker(server: &MockServer) -> GitHubTrackerWriteClient {
        let client = Arc::new(
            GitHubClient::builder()
                .api_base_url(server.uri())
                .governor_config(GovernorConfig {
                    mutation_spacing: Duration::ZERO,
                    ..GovernorConfig::default()
                })
                .build()
                .unwrap(),
        );
        let writer = GitHubTrackerWriteClient::new(client.clone(), TOKEN.to_owned().into());
        assert!(Arc::ptr_eq(writer.github_client(), &client));
        writer
    }

    #[tokio::test]
    async fn milestone_number_queries_open_milestones() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .and(body_json(json!({
                "query": "query($owner: String!, $repo: String!) { repository(owner: $owner, name: $repo) { milestones(states: [OPEN], first: 100) { nodes { number title } } } }",
                "variables": { "owner": "acme", "repo": "app" }
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": { "repository": { "milestones": { "nodes": [
                    { "number": 5, "title": "v1" }, { "number": 7, "title": "v2" }
                ] } } }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let writer = tracker(&server);
        let gateway = GitHubGateway::new(&writer, REPO);
        assert_eq!(gateway.milestone_number("v2").await.unwrap(), Some(7));
    }

    #[tokio::test]
    async fn numbered_lookups_classify_only_target_graphql_not_found_errors() {
        let server = MockServer::start().await;
        let writer = tracker(&server);
        let gateway = GitHubGateway::new(&writer, REPO);
        for (field, other, entity, name) in [
            ("issue", "pullRequest", "issue", "an Issue"),
            ("pullRequest", "issue", "pull_request", "a PullRequest"),
        ] {
            let not_found = json!({
                "type": "NOT_FOUND",
                "path": ["repository", field],
                "message": format!("Could not resolve to {name} with the number of 999.")
            });
            let forbidden = json!({
                "type": "FORBIDDEN", "path": ["repository", field], "message": "Access denied."
            });
            let nested = json!({
                "type": "NOT_FOUND", "path": ["repository", field, "author"], "message": "Author missing."
            });
            let repository = json!({
                "type": "NOT_FOUND", "path": ["repository"], "message": "Repository missing."
            });
            let sibling = json!({
                "type": "NOT_FOUND", "path": ["repository", other], "message": "Other item missing."
            });
            for (case, errors, expected_missing) in [
                ("target", vec![not_found.clone()], true),
                ("forbidden", vec![forbidden], false),
                ("nested", vec![nested], false),
                ("sibling", vec![sibling], false),
                ("repository", vec![repository.clone()], false),
                ("mixed", vec![not_found, repository], false),
            ] {
                let _response = Mock::given(method("POST"))
                    .and(path("/graphql"))
                    .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                        "data": { "repository": { (field): null } }, "errors": errors
                    })))
                    .mount_as_scoped(&server)
                    .await;
                let results = if field == "issue" {
                    [
                        gateway.live_issue(999).await.map(|_| ()),
                        gateway.blocked_by(999, REPO, 1, false).await,
                    ]
                } else {
                    [
                        gateway.live_pull(999).await.map(|_| ()),
                        gateway.mark_pull_ready(999).await.map(|_| ()),
                    ]
                };
                for result in results {
                    match (expected_missing, result) {
                        (
                            true,
                            Err(ForemandError::NotFound {
                                entity: actual,
                                key,
                            }),
                        ) => {
                            assert_eq!((actual, key.as_str()), (entity, "acme/app#999"), "{case}");
                        }
                        (
                            false,
                            Err(ForemandError::GitHub(GitHubError::GraphQl { errors: actual })),
                        ) => {
                            assert_eq!(
                                serde_json::to_value(actual).unwrap(),
                                json!(errors),
                                "{case}"
                            );
                        }
                        (_, unexpected) => panic!("{field} {case}: {unexpected:?}"),
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn pull_changes_need_a_valid_update_time_to_count_as_confirmed() {
        let server = MockServer::start().await;
        let writer = tracker(&server);
        let gateway = GitHubGateway::new(&writer, REPO);
        for (updated_at, expected) in [
            (Some(json!("2026-12-22T10:00:00Z")), Some(1_797_933_600)),
            (Some(Value::Null), None),
            (Some(json!("just now")), None),
            (None, None),
        ] {
            let mut node = json!({ "id": "PR_7", "headRefOid": "head" });
            let mut closed = json!({ "number": 7, "head": { "sha": "head" } });
            if let Some(time) = &updated_at {
                node["updatedAt"] = time.clone();
                closed["updated_at"] = time.clone();
            }
            let changed = json!({ "pullRequest": node });
            let _mutation = Mock::given(method("POST"))
                .and(path("/graphql"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": {
                    "repository": { "pullRequest": { "id": "PR_7" } },
                    "enablePullRequestAutoMerge": changed,
                    "disablePullRequestAutoMerge": changed,
                    "mergePullRequest": changed,
                    "markPullRequestReadyForReview": changed
                } })))
                .mount_as_scoped(&server)
                .await;
            let _close = Mock::given(method("PATCH"))
                .and(path("/repos/acme/app/pulls/7"))
                .respond_with(ResponseTemplate::new(200).set_body_json(closed))
                .mount_as_scoped(&server)
                .await;
            for (change, result) in [
                ("close", gateway.close_pull(7).await),
                ("ready", gateway.mark_pull_ready(7).await),
                ("disarm", gateway.disable_auto_merge(7).await),
                (
                    "arm",
                    gateway
                        .enable_auto_merge(7, "head", MergeMethod::Squash)
                        .await,
                ),
                (
                    "merge",
                    gateway.merge_pull(7, "head", MergeMethod::Squash).await,
                ),
            ] {
                let expected = expected.map(|updated_at| PullWrite {
                    updated_at,
                    head_sha: "head".into(),
                });
                assert_eq!(result.ok(), expected, "{change} {updated_at:?}");
            }
        }
    }

    #[tokio::test]
    async fn repo_scoped_reads_accept_query_strings() {
        let server = MockServer::start().await;
        let endpoint = "/repos/acme/app/issues";
        let expected = json!([{ "number": 7 }]);
        Mock::given(method("GET"))
            .and(path(endpoint))
            .and(query_param("state", "all"))
            .and(query_param("per_page", "100"))
            .respond_with(ResponseTemplate::new(200).set_body_json(&expected))
            .mount(&server)
            .await;

        let result = tracker(&server)
            .rest_get(REPO, &format!("{endpoint}?state=all&per_page=100"))
            .await
            .unwrap();
        assert_eq!(result, expected);
    }

    #[tokio::test]
    async fn git_blob_reads_use_raw_media_type_and_enforce_the_byte_limit()
    -> Result<(), Box<dyn std::error::Error>> {
        let server = MockServer::start().await;
        let oid = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let bytes = vec![255; 1024 * 1024 + 1];
        Mock::given(method("GET"))
            .and(path(format!("/repos/acme/app/git/blobs/{oid}")))
            .and(header("accept", "application/vnd.github.raw+json"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes.clone()))
            .mount(&server)
            .await;
        let writer = tracker(&server);
        let gateway = GitHubGateway::new(&writer, REPO);
        assert!(gateway.git_blob(oid, bytes.len()).await? == Some(bytes));
        assert!(gateway.git_blob(oid, 1024 * 1024).await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn invalid_repo_scoped_requests_do_not_reach_github() {
        let server = MockServer::start().await;
        let writer = tracker(&server);
        for target in [
            "https://example.test/repos/acme/app/issues",
            "/repos/acme/app/../other/issues?state=all",
            "/repos/acme/app/./issues",
            "/repos/acme/app/%2E%2e/other/issues",
            "/repos/acme/app/issues%2f1",
            "/repos/acme/app/issues%5c1",
            "/repos/acme/app/issues\\1",
            "/repos/other/app/issues/1?state=all",
            "/repos/acme/app",
            "/repos/acme/app/issues?",
            "/repos/acme/app/issues??",
            "/repos/acme/app/issues?state=all?page=2",
            "/repos/acme/app/issues#frag",
            "/repos/acme/app/issues?state=all#frag",
            "/repos/acme/app/issues?state=all\\x",
            "/repos/acme/app/issues?state=all x",
            "/repos/acme/app/issues?state=all\u{007f}",
            "/repos/acme/app/issues?state=all\u{001f}",
            "/repos/acme/app/issues\n/1",
            "/repos/acme/app/issues 1",
            "/repos/acme/app//issues/1",
        ] {
            let read = writer.rest_get(REPO, target).await;
            let array = writer.rest_get_paginated(REPO, target).await;
            let envelope = writer
                .rest_get_paginated_envelope(REPO, target, "check_runs")
                .await;
            let write = writer
                .rest_json(REPO, WriteMethod::Post, target, None)
                .await;
            assert!(
                matches!(read, Err(ForemandError::InvalidParams(_))),
                "{target:?}"
            );
            assert!(
                matches!(array, Err(ForemandError::InvalidParams(_))),
                "{target:?}"
            );
            assert!(
                matches!(envelope, Err(ForemandError::InvalidParams(_))),
                "{target:?}"
            );
            assert!(
                matches!(write, Err(ForemandError::InvalidParams(_))),
                "{target:?}"
            );
        }
        let query = writer
            .rest_json(
                REPO,
                WriteMethod::Post,
                "/repos/acme/app/issues?state=all",
                None,
            )
            .await;
        let delete = writer
            .rest_json(
                REPO,
                WriteMethod::Delete,
                "/repos/acme/app/issues/7/labels/blocked",
                Some(json!({ "unexpected": true })),
            )
            .await;
        assert!(matches!(query, Err(ForemandError::InvalidParams(_))));
        assert!(matches!(delete, Err(ForemandError::InvalidParams(_))));
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn repo_scoped_reads_follow_link_pages_for_arrays_and_envelopes() {
        let server = MockServer::start().await;
        let writer = tracker(&server);
        let expected: Vec<_> = (1..=36).map(|id| json!({ "id": id })).collect();
        for (endpoint, field) in [
            ("/repos/acme/app/issues/7/comments", None),
            (
                "/repos/acme/app/commits/abc123/check-runs",
                Some("check_runs"),
            ),
        ] {
            let page = |items: &[Value]| match field {
                Some(key) => json!({ (key): items }),
                None => json!(items),
            };
            Mock::given(method("GET"))
                .and(path(endpoint))
                .and(header("authorization", "Bearer secret-tok"))
                .and(query_param("filter", "all"))
                .and(query_param("page", "1"))
                .and(query_param("per_page", "100"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .insert_header(
                            "link",
                            format!(r#"<{}{endpoint}?cursor=next>; rel="next""#, server.uri()),
                        )
                        .set_body_json(page(&expected[..30])),
                )
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path(endpoint))
                .and(header("authorization", "Bearer secret-tok"))
                .and(query_param("cursor", "next"))
                .respond_with(ResponseTemplate::new(200).set_body_json(page(&expected[30..])))
                .expect(1)
                .mount(&server)
                .await;

            let target = format!("{endpoint}?filter=all");
            let actual = match field {
                Some(key) => writer.rest_get_paginated_envelope(REPO, &target, key).await,
                None => writer.rest_get_paginated(REPO, &target).await,
            }
            .unwrap();
            assert_eq!(actual, expected, "{endpoint}");
        }
    }

    #[tokio::test]
    async fn tracker_client_executes_rest_and_graphql() {
        let server = MockServer::start().await;
        let issue = "/repos/acme/app/issues/7";
        let comments = "/repos/acme/app/issues/7/comments";
        let label = "/repos/acme/app/issues/7/labels/blocked";
        let gql_data = json!({ "closeIssue": { "issue": { "number": 7 } } });
        for (verb, target, status, response) in [
            ("GET", issue, 200, json!({ "number": 7, "state": "open" })),
            ("POST", comments, 201, json!({ "id": 99 })),
            ("DELETE", label, 204, Value::Null),
            ("POST", "/graphql", 200, json!({ "data": gql_data })),
        ] {
            let mut template = ResponseTemplate::new(status);
            if !response.is_null() {
                template = template.set_body_json(response);
            }
            Mock::given(method(verb))
                .and(path(target))
                .and(header("authorization", "Bearer secret-tok"))
                .respond_with(template)
                .mount(&server)
                .await;
        }

        let writer = tracker(&server);
        let fetched = writer.rest_get(REPO, issue).await.unwrap();
        assert_eq!(fetched["number"], 7);
        let created = writer
            .rest_json(
                REPO,
                WriteMethod::Post,
                comments,
                Some(json!({ "body": "hello" })),
            )
            .await
            .unwrap();
        assert_eq!(created["id"], 99);
        let deleted = writer
            .rest_json(REPO, WriteMethod::Delete, label, None)
            .await
            .unwrap();
        assert_eq!(deleted, Value::Null);
        let query = writer
            .graphql_query(REPO, "query { viewer { login } }", json!({}))
            .await
            .unwrap();
        assert_eq!(query, gql_data);
        let mutation = writer
            .graphql_mutation(
                REPO,
                "mutation($id: ID!) { closeIssue(input: { issueId: $id }) { issue { number } } }",
                json!({ "id": "I_1" }),
            )
            .await
            .unwrap();
        assert_eq!(mutation, gql_data);
    }
}
