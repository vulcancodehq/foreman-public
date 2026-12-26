//! The PR's stated intent: its title and description, and the issues it closes.

use std::borrow::Cow;

use foreman_contract::body::section;
use foreman_github::{GitHubClient, GitHubError, GraphQlErrorItem, RequestOptions};
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use serde_json::json;

pub const MAX_CONTEXT_BYTES: usize = 48 * 1024;
const MAX_FIELD_BYTES: usize = 20_000;

/// GitHub lists edits newest first, so the last one holds the body as filed. Its neighbour proves
/// the order.
const CONTEXT_QUERY: &str = "query($owner: String!, $name: String!, $pr: Int!) {
  repository(owner: $owner, name: $name) { pullRequest(number: $pr) {
    title body
    closingIssuesReferences(first: 20) { totalCount nodes {
      number title body repository { nameWithOwner }
      parent { number title body }
      userContentEdits(last: 2) { nodes { diff editedAt } }
    } }
  } }
}";

/// Asked when GitHub withholds the PR because it refuses a linked issue.
const PR_ONLY_QUERY: &str = "query($owner: String!, $name: String!, $pr: Int!) {
  repository(owner: $owner, name: $name) { pullRequest(number: $pr) {
    title body
    closingIssuesReferences { totalCount }
  } }
}";

/// Serialized as JSON for the reviewer model, so no text can pass for another field.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct ReviewContext {
    title: String,
    description: String,
    linked_issues: Vec<LinkedIssue>,
    unreadable_linked_issues: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct LinkedIssue {
    /// `#12`, or `owner/repo#12` for an issue of another repository.
    issue: String,
    title: String,
    current_body: String,
    filed: FiledIntent,
    parent: Option<ParentIssue>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum FiledIntent {
    Sections {
        goal: Option<String>,
        done_when: Option<String>,
    },
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct ParentIssue {
    number: u64,
    title: String,
    goal: Option<String>,
}

#[derive(Deserialize)]
struct ContextData {
    repository: RepositoryNode,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RepositoryNode {
    pull_request: PullNode,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PullNode {
    title: String,
    body: String,
    closing_issues_references: Option<IssueConnection>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IssueConnection {
    total_count: usize,
    nodes: Option<Vec<Option<IssueNode>>>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IssueNode {
    number: u64,
    title: String,
    body: String,
    repository: RepoName,
    parent: Option<ParentNode>,
    user_content_edits: Option<EditConnection>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RepoName {
    name_with_owner: String,
}
#[derive(Deserialize)]
struct ParentNode {
    number: u64,
    title: String,
    body: String,
}
#[derive(Deserialize)]
struct EditConnection {
    nodes: Option<Vec<Option<EditNode>>>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EditNode {
    /// The whole body as of this edit.
    diff: Option<String>,
    edited_at: String,
}

impl ReviewContext {
    /// `repo` is `owner/name`. A linked issue the reviewer may not read is counted, not an error.
    pub async fn fetch(
        github: &GitHubClient,
        token: &SecretString,
        repo: &str,
        pr: u64,
    ) -> Result<Self, GitHubError> {
        let (owner, name) = repo.split_once('/').unwrap_or((repo, ""));
        let variables = json!({ "owner": owner, "name": name, "pr": pr });
        let (data, errors) = github
            .graphql_partial::<_, ContextData>(
                token,
                CONTEXT_QUERY,
                &variables,
                RequestOptions::default(),
            )
            .await?;
        if !errors.iter().all(is_refused_linked_issue) {
            return Err(GitHubError::GraphQl { errors });
        }
        let mut context = data.and_then(|data| Self::from_data(repo, data));
        if context.is_none() && !errors.is_empty() {
            let data = github
                .graphql(token, PR_ONLY_QUERY, &variables, RequestOptions::default())
                .await?;
            context = Self::from_data(repo, data);
        }
        context.ok_or(GitHubError::GraphQlEmptyData)
    }

    /// Returns nothing when GitHub withheld the list of linked issues.
    fn from_data(repo: &str, data: ContextData) -> Option<Self> {
        let pull = data.repository.pull_request;
        let linked = pull.closing_issues_references?;
        let linked_issues: Vec<_> = linked
            .nodes
            .into_iter()
            .flatten()
            .flatten()
            .map(|node| LinkedIssue::from_node(repo, node))
            .collect();
        Some(Self {
            title: pull.title,
            description: pull.body,
            unreadable_linked_issues: linked.total_count.saturating_sub(linked_issues.len()),
            linked_issues,
        })
    }

    #[cfg(test)]
    pub(crate) fn from_description(description: impl Into<String>) -> Self {
        Self {
            description: description.into(),
            ..Self::default()
        }
    }

    pub(crate) fn description(&self) -> &str {
        &self.description
    }

    /// The JSON the reviewer model reads, with long fields shortened until it fits
    /// [`MAX_CONTEXT_BYTES`].
    pub fn render(&self) -> String {
        let mut limit = MAX_FIELD_BYTES;
        loop {
            let text = serde_json::to_string_pretty(&self.clipped(limit))
                .unwrap_or_else(|_| "{}".to_owned());
            if text.len() <= MAX_CONTEXT_BYTES || limit == 0 {
                return text;
            }
            limit = limit * 3 / 4;
        }
    }

    fn clipped(&self, limit: usize) -> Self {
        let clip = |text: &String| clip_middle(text, limit).into_owned();
        Self {
            title: clip(&self.title),
            description: clip(&self.description),
            linked_issues: self
                .linked_issues
                .iter()
                .map(|issue| LinkedIssue {
                    issue: issue.issue.clone(),
                    title: clip(&issue.title),
                    current_body: clip(&issue.current_body),
                    filed: match &issue.filed {
                        FiledIntent::Unavailable => FiledIntent::Unavailable,
                        FiledIntent::Sections { goal, done_when } => FiledIntent::Sections {
                            goal: goal.as_ref().map(clip),
                            done_when: done_when.as_ref().map(clip),
                        },
                    },
                    parent: issue.parent.as_ref().map(|parent| ParentIssue {
                        number: parent.number,
                        title: clip(&parent.title),
                        goal: parent.goal.as_ref().map(clip),
                    }),
                })
                .collect(),
            unreadable_linked_issues: self.unreadable_linked_issues,
        }
    }

    /// One line for the posted review that names what the reviewer read.
    pub fn summary(&self) -> String {
        let references = |issues: &mut dyn Iterator<Item = &LinkedIssue>| {
            issues
                .map(|i| i.issue.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let mut line = format!(
            "Context included: {}; {}.",
            if self.description.trim().is_empty() {
                "PR title (empty description)"
            } else {
                "PR title and description"
            },
            match self.linked_issues.len() {
                0 => "no linked issues".to_owned(),
                1 => format!(
                    "linked issue {}",
                    references(&mut self.linked_issues.iter())
                ),
                _ => format!(
                    "linked issues {}",
                    references(&mut self.linked_issues.iter())
                ),
            }
        );
        let unfiled = references(
            &mut self
                .linked_issues
                .iter()
                .filter(|i| i.filed == FiledIntent::Unavailable),
        );
        if !unfiled.is_empty() {
            line.push_str(&format!(" Filed intent unavailable for {unfiled}."));
        }
        if self.unreadable_linked_issues > 0 {
            line.push_str(&format!(
                " Linked issues not read: {}.",
                self.unreadable_linked_issues
            ));
        }
        line
    }
}

impl LinkedIssue {
    fn from_node(repo: &str, node: IssueNode) -> Self {
        let home = node.repository.name_with_owner;
        let prefix = if home.eq_ignore_ascii_case(repo) {
            ""
        } else {
            &home
        };
        Self {
            issue: format!("{prefix}#{}", node.number),
            title: node.title,
            filed: filed_intent(&node.body, node.user_content_edits),
            current_body: node.body,
            parent: node.parent.map(|p| ParentIssue {
                number: p.number,
                title: p.title,
                goal: section_text(&p.body, "Goal"),
            }),
        }
    }
}

fn is_refused_linked_issue(error: &GraphQlErrorItem) -> bool {
    matches!(error.error_type.as_deref(), Some("FORBIDDEN" | "NOT_FOUND"))
        && error.path.as_ref().is_some_and(|path| {
            path.iter()
                .any(|part| part.as_str() == Some("closingIssuesReferences"))
        })
}

fn filed_intent(current_body: &str, edits: Option<EditConnection>) -> FiledIntent {
    let Some(nodes) = edits
        .and_then(|e| e.nodes)
        .and_then(|nodes| nodes.into_iter().collect::<Option<Vec<_>>>())
    else {
        return FiledIntent::Unavailable;
    };
    let filed = match nodes.as_slice() {
        [] => Some(current_body),
        [first] => first.diff.as_deref(),
        [.., newer, oldest] if newer.edited_at > oldest.edited_at => oldest.diff.as_deref(),
        _ => None,
    };
    match filed {
        Some(body) => FiledIntent::Sections {
            goal: section_text(body, "Goal"),
            done_when: section_text(body, "Done when"),
        },
        None => FiledIntent::Unavailable,
    }
}

fn section_text(body: &str, name: &str) -> Option<String> {
    section(body, name).map(|s| s.content.trim().to_owned())
}

/// Keeps both ends, because an issue's Decisions are usually its last section.
pub(crate) fn clip_middle(text: &str, max_bytes: usize) -> Cow<'_, str> {
    if text.len() <= max_bytes {
        return Cow::Borrowed(text);
    }
    let head = text.floor_char_boundary(max_bytes / 2);
    let tail = text.ceil_char_boundary(text.len() - max_bytes / 2);
    Cow::Owned(format!(
        "{}\n[{} bytes cut here]\n{}",
        &text[..head],
        tail - head,
        &text[tail..]
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn context(body: &str, total: usize, issues: Value) -> ReviewContext {
        let pull = json!({
            "title": "t", "body": body,
            "closingIssuesReferences": { "totalCount": total, "nodes": issues }
        });
        let data = json!({ "repository": { "pullRequest": pull } });
        ReviewContext::from_data("Acme/App", serde_json::from_value(data).unwrap()).unwrap()
    }

    fn issue(number: u64, repo: &str, body: &str, edits: Value) -> Value {
        json!({
            "number": number, "title": "Issue title", "body": body,
            "repository": { "nameWithOwner": repo },
            "parent": { "number": 1, "title": "Epic", "body": "## Goal\nEpic goal\n## Why\nx" },
            "userContentEdits": { "nodes": edits }
        })
    }

    fn rendered(context: &ReviewContext) -> Value {
        serde_json::from_str(&context.render()).unwrap()
    }

    #[test]
    fn filed_intent_is_the_oldest_revision() {
        let body =
            |goal: &str| format!("## Goal\n\n{goal}\n\n## Done when\n\n- [ ] {goal}\n\n## Why\nno");
        let edit = |text: Option<&str>, second: u32| json!({ "diff": text.map(body), "editedAt": format!("2026-01-01T00:00:0{second}Z") });
        let sections = |goal: &str| json!({ "sections": { "goal": goal, "done_when": format!("- [ ] {goal}") } });
        let unavailable = json!("unavailable");
        for (name, edits, filed) in [
            (
                "edited",
                json!([edit(Some("narrow"), 2), edit(Some("whole"), 1)]),
                sections("whole"),
            ),
            ("never edited", json!([]), sections("current")),
            (
                "deleted revision",
                json!([edit(Some("narrow"), 2), edit(None, 1)]),
                unavailable.clone(),
            ),
            (
                "same second",
                json!([edit(Some("narrow"), 1), edit(Some("whole"), 1)]),
                unavailable.clone(),
            ),
            (
                "unreadable revision",
                json!([edit(Some("narrow"), 2), null]),
                unavailable.clone(),
            ),
            ("unreadable history", Value::Null, unavailable),
        ] {
            let ctx = context(
                "b",
                1,
                json!([issue(7, "acme/app", &body("current"), edits)]),
            );
            let shown = &rendered(&ctx)["linked_issues"][0];
            assert_eq!(shown["filed"], filed, "{name}");
            assert_eq!(shown["parent"]["goal"], "Epic goal", "{name}");
        }
    }

    #[test]
    fn long_context_fits_and_keeps_the_filed_sections() {
        let filler = "\"é\n".repeat(6_000);
        let body = format!(
            "FIRST\n## Why\n{filler}\n## Done when\nEvery source\n## Choices made\n{filler}LAST"
        );
        let issues: Vec<_> = (0..20)
            .map(|n| issue(n, "acme/app", &body, json!([])))
            .collect();
        for count in [1, 20] {
            let ctx = context(&body, count, json!(issues[..count]));
            assert!(ctx.render().len() <= MAX_CONTEXT_BYTES, "{count} issues");
            let shown = rendered(&ctx);
            for issue in shown["linked_issues"].as_array().unwrap() {
                let body = issue["current_body"].as_str().unwrap();
                assert!(body.starts_with("FIRST") && body.ends_with("LAST"));
                assert_eq!(issue["filed"]["sections"]["done_when"], "Every source");
            }
        }
    }

    #[test]
    fn only_a_refused_linked_issue_is_tolerated() {
        for (kind, field, tolerated) in [
            ("FORBIDDEN", "closingIssuesReferences", true),
            ("NOT_FOUND", "closingIssuesReferences", true),
            ("RATE_LIMITED", "closingIssuesReferences", false),
            ("FORBIDDEN", "title", false),
        ] {
            let error = json!({ "message": "m", "type": kind, "path": ["repository", "pullRequest", field, 0] });
            let error = serde_json::from_value(error).unwrap();
            assert_eq!(
                is_refused_linked_issue(&error),
                tolerated,
                "{kind} at {field}"
            );
        }
    }

    #[test]
    fn a_description_cannot_pass_for_a_linked_issue() {
        let real = context("PR", 1, json!([issue(7, "acme/app", "narrow", json!([]))]));
        let fake = context(&real.render(), 0, json!([]));
        assert_eq!(rendered(&fake)["linked_issues"], json!([]));
    }

    #[test]
    fn the_summary_names_every_issue_read_and_counts_the_others() {
        let linked = json!([
            issue(7, "acme/app", "b", json!([])),
            null,
            issue(8, "other/repo", "b", Value::Null)
        ]);
        let summary = context("b", 5, linked).summary();
        assert_eq!(summary.matches("#7").count(), 1, "{summary}");
        assert_eq!(summary.matches("other/repo#8").count(), 2, "{summary}");
        assert!(summary.contains('3'), "{summary}");
    }
}
