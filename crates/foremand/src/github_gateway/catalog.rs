use std::collections::BTreeSet;

use foreman_contract::config::MergeMethod;
use foreman_contract::snapshot::{IssueState, Milestone, RepoSettings};
use foreman_git::validate_git_ref;
use foreman_github::GitHubError;
use foreman_protocol::encode_path_segments;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::{ForemandError, ForemandResult};

use super::GitHubGateway;

const MAX_CATALOG_PAGES: usize = 20;

const REPO_CATALOG_QUERY: &str = "query($owner: String!, $repo: String!) { repository(owner: $owner, name: $repo) { defaultBranchRef { name } autoMergeAllowed squashMergeAllowed mergeCommitAllowed rebaseMergeAllowed pinnedIssues(first: 100) { nodes { issue { number } } pageInfo { hasNextPage endCursor } } issueTypes(first: 100) { nodes { name } pageInfo { hasNextPage endCursor } } labels(first: 100) { nodes { name } pageInfo { hasNextPage endCursor } } milestones(first: 100, states: [OPEN, CLOSED]) { nodes { number title state } pageInfo { hasNextPage endCursor } } } }";
const PINNED_ISSUES_PAGE_QUERY: &str = "query($owner: String!, $repo: String!, $after: String!) { repository(owner: $owner, name: $repo) { pinnedIssues(first: 100, after: $after) { nodes { issue { number } } pageInfo { hasNextPage endCursor } } } }";
const ISSUE_TYPES_PAGE_QUERY: &str = "query($owner: String!, $repo: String!, $after: String!) { repository(owner: $owner, name: $repo) { issueTypes(first: 100, after: $after) { nodes { name } pageInfo { hasNextPage endCursor } } } }";
const LABELS_PAGE_QUERY: &str = "query($owner: String!, $repo: String!, $after: String!) { repository(owner: $owner, name: $repo) { labels(first: 100, after: $after) { nodes { name } pageInfo { hasNextPage endCursor } } } }";
const MILESTONES_PAGE_QUERY: &str = "query($owner: String!, $repo: String!, $after: String!) { repository(owner: $owner, name: $repo) { milestones(first: 100, states: [OPEN, CLOSED], after: $after) { nodes { number title state } pageInfo { hasNextPage endCursor } } } }";

/// Live repository settings, branch-rule checks and tracker vocabulary read from GitHub.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoCatalog {
    pub default_branch: String,
    pub settings: RepoSettings,
    pub required_checks: Vec<String>,
    pub pinned_issues: Vec<u64>,
    pub issue_types: Vec<String>,
    pub labels: Vec<String>,
    pub milestones: Vec<Milestone>,
    pub complete: bool,
}

impl RepoCatalog {
    /// Returns true only when every catalog source was read without truncation or missing fields.
    pub fn is_complete(&self) -> bool {
        self.complete
    }

    /// Returns true when this catalog was read for `default_branch`.
    pub fn matches_branch(&self, default_branch: &str) -> bool {
        self.default_branch == default_branch
    }

    /// Returns true when this catalog is complete and bound to `default_branch`.
    pub fn usable_for(&self, default_branch: &str) -> bool {
        self.is_complete() && self.matches_branch(default_branch)
    }

    fn incomplete(default_branch: &str) -> Self {
        Self {
            default_branch: default_branch.to_owned(),
            settings: RepoSettings {
                auto_merge_allowed: false,
                merge_methods_allowed: Vec::new(),
            },
            required_checks: Vec::new(),
            pinned_issues: Vec::new(),
            issue_types: Vec::new(),
            labels: Vec::new(),
            milestones: Vec::new(),
            complete: false,
        }
    }
}

struct CatalogMetadata {
    settings: RepoSettings,
    pinned_issues: Vec<u64>,
    issue_types: Vec<String>,
    labels: Vec<String>,
    milestones: Vec<Milestone>,
}

impl GitHubGateway<'_> {
    pub(crate) async fn repo_catalog(&self, default_branch: &str) -> ForemandResult<RepoCatalog> {
        let mut catalog = RepoCatalog::incomplete(default_branch);
        let rules_path = self.rest_path(&format!(
            "rules/branches/{}",
            encode_ref_segments(default_branch)?
        ))?;
        let data = match self.repo_query(REPO_CATALOG_QUERY, json!({})).await {
            Ok(data) => data,
            Err(ForemandError::GitHub(GitHubError::GraphQl { .. })) => return Ok(catalog),
            Err(error) => return Err(error),
        };
        let Some(metadata) = self.read_catalog_metadata(&data, default_branch).await? else {
            return Ok(catalog);
        };
        let rules = match self.writer.rest_get_paginated(self.repo, &rules_path).await {
            Ok(rules) => rules,
            Err(ForemandError::Plan(_)) => return Ok(catalog),
            Err(error) => return Err(error),
        };
        let Some(required_checks) = parse_required_checks(&rules) else {
            return Ok(catalog);
        };
        catalog.settings = metadata.settings;
        catalog.required_checks = required_checks;
        catalog.pinned_issues = metadata.pinned_issues;
        catalog.issue_types = metadata.issue_types;
        catalog.labels = metadata.labels;
        catalog.milestones = metadata.milestones;
        catalog.complete = true;
        Ok(catalog)
    }

    async fn read_catalog_metadata(
        &self,
        data: &Value,
        default_branch: &str,
    ) -> ForemandResult<Option<CatalogMetadata>> {
        let Some(repo) = data.get("repository").filter(|value| value.is_object()) else {
            return Ok(None);
        };
        if repo
            .pointer("/defaultBranchRef/name")
            .and_then(Value::as_str)
            != Some(default_branch)
        {
            return Ok(None);
        }
        let Some(settings) = catalog_settings(repo) else {
            return Ok(None);
        };
        let Some(pinned_issues) = self
            .catalog_connection(
                repo.get("pinnedIssues"),
                "pinnedIssues",
                PINNED_ISSUES_PAGE_QUERY,
                pinned_issue_number,
            )
            .await?
        else {
            return Ok(None);
        };
        let Some(issue_types) = self
            .catalog_connection(
                repo.get("issueTypes"),
                "issueTypes",
                ISSUE_TYPES_PAGE_QUERY,
                catalog_name,
            )
            .await?
        else {
            return Ok(None);
        };
        let Some(labels) = self
            .catalog_connection(
                repo.get("labels"),
                "labels",
                LABELS_PAGE_QUERY,
                catalog_name,
            )
            .await?
        else {
            return Ok(None);
        };
        let Some(mut milestones) = self
            .catalog_connection(
                repo.get("milestones"),
                "milestones",
                MILESTONES_PAGE_QUERY,
                catalog_milestone,
            )
            .await?
        else {
            return Ok(None);
        };
        milestones.sort_by_key(|milestone| milestone.number);
        milestones.dedup_by_key(|milestone| milestone.number);
        Ok(Some(CatalogMetadata {
            settings,
            pinned_issues: dedup_sorted(pinned_issues),
            issue_types: dedup_sorted(issue_types),
            labels: dedup_sorted(labels),
            milestones,
        }))
    }

    async fn catalog_connection<T>(
        &self,
        first: Option<&Value>,
        field: &'static str,
        page_query: &str,
        parse: impl Fn(&Value) -> Option<T>,
    ) -> ForemandResult<Option<Vec<T>>> {
        let Some(mut page) = first.cloned() else {
            return Ok(None);
        };
        let mut values = Vec::new();
        let mut seen_cursors = BTreeSet::new();
        for page_index in 0..MAX_CATALOG_PAGES {
            let Some((nodes, cursor)) = catalog_page(&page) else {
                return Ok(None);
            };
            for node in &nodes {
                let Some(value) = parse(node) else {
                    return Ok(None);
                };
                values.push(value);
            }
            let Some(cursor) = cursor else {
                return Ok(Some(values));
            };
            if !seen_cursors.insert(cursor.clone()) || page_index + 1 >= MAX_CATALOG_PAGES {
                return Ok(None);
            }
            let data = match self
                .repo_query(page_query, json!({ "after": cursor }))
                .await
            {
                Ok(data) => data,
                Err(ForemandError::GitHub(GitHubError::GraphQl { .. })) => return Ok(None),
                Err(error) => return Err(error),
            };
            let Some(next) = data.get("repository").and_then(|repo| repo.get(field)) else {
                return Ok(None);
            };
            page = next.clone();
        }
        Ok(None)
    }
}

fn catalog_page(page: &Value) -> Option<(Vec<Value>, Option<String>)> {
    let nodes = page.get("nodes")?.as_array()?.clone();
    let info = page.get("pageInfo")?;
    if !info.get("hasNextPage")?.as_bool()? {
        return Some((nodes, None));
    }
    let cursor = info.get("endCursor")?.as_str()?.trim();
    if cursor.is_empty() {
        return None;
    }
    Some((nodes, Some(cursor.to_owned())))
}

fn catalog_settings(repo: &Value) -> Option<RepoSettings> {
    let (auto, squash, merge, rebase) = (|| {
        Some((
            repo.get("autoMergeAllowed")?.as_bool()?,
            repo.get("squashMergeAllowed")?.as_bool()?,
            repo.get("mergeCommitAllowed")?.as_bool()?,
            repo.get("rebaseMergeAllowed")?.as_bool()?,
        ))
    })()?;
    let mut merge_methods_allowed = Vec::new();
    for (allowed, method) in [
        (squash, MergeMethod::Squash),
        (merge, MergeMethod::Merge),
        (rebase, MergeMethod::Rebase),
    ] {
        if allowed {
            merge_methods_allowed.push(method);
        }
    }
    Some(RepoSettings {
        auto_merge_allowed: auto,
        merge_methods_allowed,
    })
}

fn pinned_issue_number(node: &Value) -> Option<u64> {
    node.pointer("/issue/number")?.as_u64().filter(|n| *n > 0)
}

fn catalog_name(node: &Value) -> Option<String> {
    node.get("name")?
        .as_str()
        .filter(|name| !name.trim().is_empty())
        .map(ToOwned::to_owned)
}

fn catalog_milestone(node: &Value) -> Option<Milestone> {
    let number = node.get("number")?.as_u64().filter(|n| *n > 0)?;
    let title = node
        .get("title")?
        .as_str()
        .filter(|title| !title.trim().is_empty())?;
    let state = match node.get("state")?.as_str()? {
        "OPEN" => IssueState::Open,
        "CLOSED" => IssueState::Closed,
        _ => return None,
    };
    Some(Milestone {
        number,
        title: title.to_owned(),
        state,
    })
}

fn dedup_sorted<T: Ord>(mut values: Vec<T>) -> Vec<T> {
    values.sort();
    values.dedup();
    values
}

fn parse_required_checks(rules: &[Value]) -> Option<Vec<String>> {
    let mut checks = BTreeSet::new();
    for rule in rules {
        let rule = rule.as_object()?;
        if rule.get("type")?.as_str()? == "required_status_checks" {
            let entries = rule
                .get("parameters")?
                .get("required_status_checks")?
                .as_array()?;
            for entry in entries {
                let context = entry.get("context")?.as_str()?;
                if context.trim().is_empty() {
                    return None;
                }
                checks.insert(context.to_owned());
            }
        }
    }
    Some(checks.into_iter().collect())
}

fn encode_ref_segments(git_ref: &str) -> ForemandResult<String> {
    validate_git_ref(git_ref)
        .map_err(|_| ForemandError::InvalidParams("invalid default branch ref".into()))?;
    if git_ref
        .split('/')
        .any(|segment| segment.is_empty() || segment == "." || segment == "..")
    {
        return Err(ForemandError::InvalidParams(
            "invalid default branch ref segment".into(),
        ));
    }
    Ok(encode_path_segments(git_ref))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::Value;

    use super::*;
    use crate::test_support::{MockTrackerClient, RecordedCall};

    #[test]
    fn catalog_graphql_documents_have_balanced_delimiters() {
        super::super::assert_graphql_documents(&[
            REPO_CATALOG_QUERY,
            PINNED_ISSUES_PAGE_QUERY,
            ISSUE_TYPES_PAGE_QUERY,
            LABELS_PAGE_QUERY,
            MILESTONES_PAGE_QUERY,
        ]);
    }

    #[tokio::test]
    async fn catalog_reads_repository_metadata_and_branch_rules() {
        let writer = MockTrackerClient::new(1);
        writer.state().config_yaml = Some(
            "contract: 2\nareas: [core]\ncontrol_issue: 1\nmerge:\n  required_checks: [CI]\n"
                .to_owned(),
        );
        let gateway = GitHubGateway::new(&writer, "acme/app");
        let catalog = gateway.repo_catalog("main").await.unwrap();
        assert!(catalog.usable_for("main"));
        assert!(!catalog.usable_for("feature/x"));
        assert_eq!(catalog.required_checks, ["CI"]);
        assert_eq!(catalog.pinned_issues, [1]);
        assert_eq!(catalog.issue_types, ["Bug", "Epic", "Feature", "Task"]);
        assert!(catalog.labels.iter().any(|label| label == "area: core"));

        let mut live_branch = crate::test_support::complete_repo_catalog("feature/x", None);
        live_branch.required_checks = vec!["CI".to_owned()];
        writer.state().catalog = Some(live_branch);
        let catalog = gateway.repo_catalog("feature/x").await.unwrap();
        assert!(catalog.usable_for("feature/x"));
        assert!(writer.calls().iter().any(|call| matches!(
            call,
            RecordedCall::RestGet(path)
                if path == "/repos/acme/app/rules/branches/feature/x"
        )));

        writer.override_response(Arc::new(|_, _, call| match call {
            RecordedCall::GraphqlQuery(query, _) if query.contains("autoMergeAllowed") => {
                Some(Ok(json!({ "repository": {
                    "defaultBranchRef": { "name": "trunk" },
                    "autoMergeAllowed": true,
                    "squashMergeAllowed": true,
                    "mergeCommitAllowed": false,
                    "rebaseMergeAllowed": false,
                    "pinnedIssues": { "nodes": [], "pageInfo": { "hasNextPage": false, "endCursor": null } },
                    "issueTypes": { "nodes": [], "pageInfo": { "hasNextPage": false, "endCursor": null } },
                    "labels": { "nodes": [], "pageInfo": { "hasNextPage": false, "endCursor": null } },
                    "milestones": { "nodes": [], "pageInfo": { "hasNextPage": false, "endCursor": null } }
                } })))
            }
            _ => None,
        }));
        let mismatched = gateway.repo_catalog("main").await.unwrap();
        assert!(!mismatched.is_complete());
    }

    #[tokio::test]
    async fn catalog_paginates_connections_and_fails_incomplete_on_truncation_or_malformed_rules() {
        let writer = MockTrackerClient::new(1);
        let page = |labels: Vec<Value>, has_next: bool, cursor: Option<&str>| {
            json!({ "repository": {
                "defaultBranchRef": { "name": "main" },
                "autoMergeAllowed": true,
                "squashMergeAllowed": true,
                "mergeCommitAllowed": false,
                "rebaseMergeAllowed": false,
                "pinnedIssues": { "nodes": [], "pageInfo": { "hasNextPage": false, "endCursor": null } },
                "issueTypes": { "nodes": [{"name": "Task"}], "pageInfo": { "hasNextPage": false, "endCursor": null } },
                "labels": { "nodes": labels, "pageInfo": { "hasNextPage": has_next, "endCursor": cursor } },
                "milestones": { "nodes": [], "pageInfo": { "hasNextPage": false, "endCursor": null } }
            } })
        };
        writer.override_response(Arc::new(move |_, _, call| match call {
            RecordedCall::GraphqlQuery(query, _) if query.contains("autoMergeAllowed") => Some(Ok(page(
                vec![json!({"name": "area: core"})],
                true,
                Some("next"),
            ))),
            RecordedCall::GraphqlQuery(query, vars)
                if query.contains("labels(first: 100, after:")
                    && vars["after"] == json!("next") =>
            {
                Some(Ok(page(vec![json!({"name": "spec: ready"})], false, None)))
            }
            RecordedCall::RestGet(path) if path.contains("/rules/branches/") => Some(Ok(json!([
                {"type": "required_status_checks", "parameters": {"required_status_checks": [{"context": "CI"}, {"context": "CI"}]}},
                {"type": "pull_request"}
            ]))),
            _ => None,
        }));
        let gateway = GitHubGateway::new(&writer, "acme/app");
        let catalog = gateway.repo_catalog("main").await.unwrap();
        assert!(catalog.is_complete());
        assert_eq!(catalog.labels, ["area: core", "spec: ready"]);
        assert_eq!(catalog.required_checks, ["CI"]);

        writer.override_response(Arc::new(move |_, _, call| match call {
            RecordedCall::GraphqlQuery(query, _) if query.contains("autoMergeAllowed") => {
                Some(Ok(page(vec![json!({"name": "area: core"})], true, None)))
            }
            _ => None,
        }));
        let truncated = gateway.repo_catalog("main").await.unwrap();
        assert!(!truncated.is_complete());

        writer.override_response(Arc::new(move |_, _, call| match call {
            RecordedCall::GraphqlQuery(query, _) if query.contains("autoMergeAllowed") => {
                Some(Ok(page(vec![json!({"name": "area: core"})], false, None)))
            }
            RecordedCall::RestGet(path) if path.contains("/rules/branches/") => {
                Some(Ok(json!([{"type": "required_status_checks"}])))
            }
            _ => None,
        }));
        let malformed_rules = gateway.repo_catalog("main").await.unwrap();
        assert!(!malformed_rules.is_complete());
    }

    #[tokio::test]
    async fn catalog_rejects_traversal_branches_before_calling_github() {
        let writer = MockTrackerClient::new(1);
        let gateway = GitHubGateway::new(&writer, "acme/app");
        for branch in ["", "refs/../main", "feature//x", "feature/."] {
            assert!(matches!(
                gateway.repo_catalog(branch).await,
                Err(ForemandError::InvalidParams(_))
            ));
        }
        assert!(writer.calls().is_empty());
    }
}
