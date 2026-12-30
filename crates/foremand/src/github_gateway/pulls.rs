use std::collections::BTreeSet;

use foreman_contract::config::MergeMethod;
use foreman_contract::pr_attention::decode_closing_issues_connection;
use foreman_contract::snapshot::{BaseComparison, ComparisonStatus};
use foreman_github::GitHubError;
use foreman_protocol::{MergeableLocal, is_zero_sha, validate_commit_sha};
use foreman_store::parse_rfc3339_to_unix;
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};

use crate::error::{ForemandError, ForemandResult};

use super::{
    GitHubGateway, NumberedItem, RepositoryName, WriteMethod, decode_items, default_if_invalid,
    response_at,
};

const PULL_ID_QUERY: &str = "query($owner: String!, $repo: String!, $number: Int!) { repository(owner: $owner, name: $repo) { pullRequest(number: $number) { id } } }";
macro_rules! live_pull_query {
    ($history:literal) => {
        concat!(
            "query($owner: String!, $repo: String!, $number: Int!) { repository(owner: $owner, name: $repo) { pullRequest(number: $number) { id state body isDraft headRefName headRefOid baseRefOid baseRefName mergeable baseRepository { nameWithOwner } mergeCommit { oid } mergedAt updatedAt autoMergeRequest { mergeMethod } closingIssuesReferences(first: 50) { pageInfo { hasNextPage } nodes { number repository { nameWithOwner } } }",
            $history,
            " } } }"
        )
    };
}
const LIVE_PULL_QUERY: &str = live_pull_query!("");
const ARMING_PULL_QUERY: &str = live_pull_query!(
    " author { __typename login } armingEvents: timelineItems(last: 1, itemTypes: [AUTO_MERGE_ENABLED_EVENT, AUTO_SQUASH_ENABLED_EVENT, AUTO_REBASE_ENABLED_EVENT, AUTO_MERGE_DISABLED_EVENT]) { nodes { __typename ... on AutoMergeDisabledEvent { createdAt actor { __typename login } } } } forcePushes: timelineItems(last: 1, itemTypes: [HEAD_REF_FORCE_PUSHED_EVENT]) { nodes { ... on HeadRefForcePushedEvent { createdAt afterCommit { oid } } } } commits(last: 1) { nodes { commit { oid committedDate } } }"
);
const ENABLE_AUTO_MERGE: &str = "mutation($pullRequestId: ID!, $expectedHeadOid: GitObjectID!, $mergeMethod: PullRequestMergeMethod!) { enablePullRequestAutoMerge(input: { pullRequestId: $pullRequestId, expectedHeadOid: $expectedHeadOid, mergeMethod: $mergeMethod }) { pullRequest { id updatedAt headRefOid } } }";
const MERGE_PULL_REQUEST: &str = "mutation($pullRequestId: ID!, $expectedHeadOid: GitObjectID!, $mergeMethod: PullRequestMergeMethod!) { mergePullRequest(input: { pullRequestId: $pullRequestId, expectedHeadOid: $expectedHeadOid, mergeMethod: $mergeMethod }) { pullRequest { id updatedAt headRefOid } } }";
const DISABLE_AUTO_MERGE: &str = "mutation($pullRequestId: ID!) { disablePullRequestAutoMerge(input: { pullRequestId: $pullRequestId }) { pullRequest { id updatedAt headRefOid } } }";
const MARK_PR_READY: &str = "mutation($pullRequestId: ID!) { markPullRequestReadyForReview(input: { pullRequestId: $pullRequestId }) { pullRequest { id isDraft updatedAt headRefOid } } }";
const FILE_AT_REF_QUERY: &str = "query($owner: String!, $repo: String!, $expr: String!) { repository(owner: $owner, name: $repo) { object(expression: $expr) { ... on Blob { text isTruncated } } } }";

#[cfg(test)]
#[test]
fn pull_graphql_documents_have_balanced_delimiters() {
    super::assert_graphql_documents(&[
        PULL_ID_QUERY,
        LIVE_PULL_QUERY,
        ARMING_PULL_QUERY,
        ENABLE_AUTO_MERGE,
        MERGE_PULL_REQUEST,
        DISABLE_AUTO_MERGE,
        MARK_PR_READY,
        FILE_AT_REF_QUERY,
    ]);
}

#[derive(Debug, Clone)]
pub(crate) struct LivePull {
    pub state: String,
    pub body: Option<String>,
    pub draft: bool,
    pub branch: String,
    pub head_sha: String,
    pub base_sha: Option<String>,
    pub base_ref_name: Option<String>,
    pub mergeable: MergeableLocal,
    pub base_repo: Option<String>,
    pub merge_commit: Option<String>,
    pub merged_at: Option<String>,
    /// GitHub's time for the last update, or 0 when it sent none.
    pub updated_at: i64,
    pub auto_merge: bool,
    pub closing_issues: Vec<u64>,
    pub closing_issues_complete: bool,
}

/// What GitHub's history says about arming a pull request without being asked to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DisarmState {
    /// Auto-merge is on or was never switched off.
    NotDisarmed,
    /// The current head was pushed after auto-merge was last switched off. Its approval ends the
    /// hold.
    NewerHead,
    Standing(Disarm),
    /// The history is unreadable or contradicts the pull request.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Disarm {
    pub at: i64,
    /// Empty when GitHub no longer knows the account.
    pub actor: String,
    /// The bot that opened the pull request switched auto-merge off.
    pub by_opening_bot: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ArmingHistory {
    author: Option<Actor>,
    arming_events: Nodes<ArmingEvent>,
    force_pushes: Nodes<ForcePush>,
    commits: Nodes<PullCommit>,
}

#[derive(Deserialize)]
struct Nodes<T> {
    nodes: Vec<T>,
}

#[derive(PartialEq, Eq, Deserialize)]
struct Actor {
    #[serde(rename = "__typename")]
    kind: String,
    login: String,
}

#[derive(Deserialize)]
#[serde(tag = "__typename", rename_all_fields = "camelCase")]
enum ArmingEvent {
    #[serde(
        rename = "AutoMergeEnabledEvent",
        alias = "AutoSquashEnabledEvent",
        alias = "AutoRebaseEnabledEvent"
    )]
    Enabled,
    #[serde(rename = "AutoMergeDisabledEvent")]
    Disabled {
        created_at: String,
        actor: Option<Actor>,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ForcePush {
    created_at: String,
    after_commit: Option<CommitOid>,
}

#[derive(Deserialize)]
struct CommitOid {
    oid: String,
}

#[derive(Deserialize)]
struct PullCommit {
    commit: HeadCommit,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HeadCommit {
    oid: String,
    committed_date: String,
}

impl ArmingHistory {
    fn disarm_state(self, head: &str) -> DisarmState {
        let (created_at, actor) = match self.arming_events.nodes.last() {
            None => return DisarmState::NotDisarmed,
            Some(ArmingEvent::Enabled) => return DisarmState::Unknown,
            Some(ArmingEvent::Disabled { created_at, actor }) => (created_at, actor),
        };
        let Some(at) = parse_rfc3339_to_unix(created_at) else {
            return DisarmState::Unknown;
        };
        if self.head_pushed_after(at, head) {
            return DisarmState::NewerHead;
        }
        DisarmState::Standing(Disarm {
            at,
            actor: actor
                .as_ref()
                .map(|actor| actor.login.clone())
                .unwrap_or_default(),
            by_opening_bot: actor.as_ref().is_some_and(|actor| actor.kind == "Bot")
                && *actor == self.author,
        })
    }

    /// GitHub gives no push time for an ordinary push, so only a later force-push of `head` or a
    /// later commit date proves it.
    fn head_pushed_after(&self, at: i64, head: &str) -> bool {
        let proves = |oid: &str, time: &str| {
            oid.eq_ignore_ascii_case(head)
                && parse_rfc3339_to_unix(time).is_some_and(|time| time > at)
        };
        self.force_pushes.nodes.iter().any(|push| {
            push.after_commit
                .as_ref()
                .is_some_and(|commit| proves(&commit.oid, &push.created_at))
        }) || self
            .commits
            .nodes
            .iter()
            .any(|node| proves(&node.commit.oid, &node.commit.committed_date))
    }
}

/// The pull request as GitHub returned it right after a change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PullWrite {
    pub updated_at: i64,
    /// Empty when GitHub sent none.
    pub head_sha: String,
}

impl PullWrite {
    fn confirmed(op: &str, updated_at: &Value, head_sha: &Value) -> ForemandResult<Self> {
        let updated_at = updated_at
            .as_str()
            .and_then(parse_rfc3339_to_unix)
            .ok_or_else(|| {
                ForemandError::Plan(format!(
                    "GitHub {op} reply has no valid update time, so the change is unconfirmed"
                ))
            })?;
        Ok(Self {
            updated_at,
            head_sha: head_sha.as_str().unwrap_or_default().to_owned(),
        })
    }
}

pub(crate) struct LivePullBase {
    pub base_ref: String,
    pub base_sha: String,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct PullNode {
    #[serde(deserialize_with = "default_if_invalid")]
    state: Option<String>,
    #[serde(deserialize_with = "default_if_invalid")]
    body: Option<String>,
    #[serde(deserialize_with = "default_if_invalid")]
    is_draft: bool,
    #[serde(deserialize_with = "default_if_invalid")]
    head_ref_name: String,
    #[serde(deserialize_with = "default_if_invalid")]
    head_ref_oid: String,
    #[serde(deserialize_with = "default_if_invalid")]
    base_ref_oid: Option<String>,
    #[serde(deserialize_with = "default_if_invalid")]
    base_ref_name: Option<String>,
    #[serde(deserialize_with = "default_if_invalid")]
    mergeable: Option<String>,
    #[serde(deserialize_with = "default_if_invalid")]
    base_repository: Option<RepositoryName>,
    #[serde(deserialize_with = "default_if_invalid")]
    merge_commit: Option<MergeCommit>,
    #[serde(deserialize_with = "default_if_invalid")]
    merged_at: Option<String>,
    #[serde(deserialize_with = "default_if_invalid")]
    updated_at: Option<String>,
    auto_merge_request: Option<Value>,
    closing_issues_references: Option<Value>,
}

#[derive(Deserialize)]
struct MergeCommit {
    oid: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub(crate) struct CheckRun {
    #[serde(deserialize_with = "default_if_invalid")]
    pub id: Option<u64>,
    #[serde(deserialize_with = "default_if_invalid")]
    pub name: Option<String>,
    #[serde(deserialize_with = "default_if_invalid")]
    pub head_sha: Option<String>,
    #[serde(deserialize_with = "default_if_invalid")]
    pub status: Option<String>,
    #[serde(deserialize_with = "default_if_invalid")]
    pub conclusion: Option<String>,
    #[serde(deserialize_with = "default_if_invalid")]
    pub external_id: Option<String>,
    #[serde(deserialize_with = "default_if_invalid")]
    pub app: Option<CheckRunApp>,
    #[serde(deserialize_with = "default_if_invalid")]
    pub output: CheckRunOutput,
}

#[derive(Deserialize)]
pub(crate) struct CheckRunApp {
    #[serde(default, deserialize_with = "known_app_id")]
    pub id: Option<u64>,
    #[serde(default, deserialize_with = "default_if_invalid")]
    pub slug: Option<String>,
    #[serde(default, deserialize_with = "default_if_invalid")]
    pub name: Option<String>,
}

fn known_app_id<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<u64>, D::Error> {
    Ok(default_if_invalid::<_, Option<u64>>(deserializer)?.filter(|&id| id != 0))
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub(crate) struct CheckRunOutput {
    #[serde(deserialize_with = "default_if_invalid")]
    pub summary: Option<String>,
    #[serde(deserialize_with = "default_if_invalid")]
    pub text: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct CommitStatus {
    pub(crate) context: String,
    pub(crate) state: String,
}

fn parse_commit_status(value: Value) -> ForemandResult<CommitStatus> {
    let status: CommitStatus = serde_json::from_value(value).map_err(|error| {
        ForemandError::Plan(format!("malformed commit status from GitHub: {error}"))
    })?;
    if status.context.trim().is_empty() {
        return Err(ForemandError::Plan(
            "malformed commit status from GitHub: blank context".into(),
        ));
    }
    if !matches!(
        status.state.trim().to_ascii_lowercase().as_str(),
        "pending" | "success" | "failure" | "error"
    ) {
        return Err(ForemandError::Plan(format!(
            "malformed commit status from GitHub: unsupported state {:?}",
            status.state
        )));
    }
    Ok(status)
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub(crate) struct Comparison {
    #[serde(deserialize_with = "default_if_invalid")]
    pub status: Option<String>,
    #[serde(deserialize_with = "default_if_invalid")]
    pub total_commits: Option<u64>,
    #[serde(deserialize_with = "default_if_invalid")]
    files: Option<Vec<Value>>,
    #[serde(skip)]
    not_found: bool,
}

#[derive(Deserialize)]
pub(crate) struct ChangedFile {
    pub filename: String,
    #[serde(default)]
    previous_filename: Option<String>,
    pub status: Option<String>,
}

impl ChangedFile {
    pub(crate) fn paths(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.filename.as_str()).chain(
            self.previous_filename
                .as_deref()
                .filter(|path| !path.is_empty()),
        )
    }
}

fn incomplete_answer(what: &str) -> ForemandError {
    let detail = format!("incomplete {what} from GitHub");
    GitHubError::Json(serde::de::Error::custom(detail)).into()
}

impl Comparison {
    fn not_found() -> Self {
        Self {
            not_found: true,
            ..Self::default()
        }
    }

    fn files(&self) -> Vec<String> {
        decode_items::<ChangedFile>(self.files.as_deref().unwrap_or_default())
            .flat_map(|file| {
                std::iter::once(file.filename)
                    .chain(file.previous_filename.filter(|path| !path.is_empty()))
            })
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    pub(crate) fn complete_files(&self) -> Option<Vec<String>> {
        Some(
            self.changed_files()
                .ok()??
                .iter()
                .flat_map(ChangedFile::paths)
                .collect::<BTreeSet<_>>()
                .into_iter()
                .map(str::to_owned)
                .collect(),
        )
    }

    /// Returns `None` when GitHub cut the list short. Both commits must be ones that GitHub has
    /// reported, so an answer without a status or a readable file list is a failed read.
    pub(crate) fn changed_files(&self) -> ForemandResult<Option<Vec<ChangedFile>>> {
        let files = self.relation()?.and(self.files.as_deref());
        let files = files.ok_or_else(|| incomplete_answer("comparison"))?;
        if self.truncated() {
            return Ok(None);
        }
        files
            .iter()
            .map(|file| {
                let file = ChangedFile::deserialize(file)?;
                let renamed = file.status.as_deref() == Some("renamed");
                if file.filename.is_empty()
                    || file.previous_filename.as_deref() == Some("")
                    || (renamed && file.previous_filename.is_none())
                {
                    return Err(incomplete_answer("comparison"));
                }
                Ok(file)
            })
            .collect::<ForemandResult<_>>()
            .map(Some)
    }

    /// How the head relates to the base, or `None` when GitHub finds no such comparison.
    pub(crate) fn relation(&self) -> ForemandResult<Option<&str>> {
        match self.status.as_deref() {
            status @ Some("identical" | "ahead" | "behind" | "diverged") => Ok(status),
            _ if self.not_found => Ok(None),
            _ => Err(incomplete_answer("comparison")),
        }
    }

    fn truncated(&self) -> bool {
        self.files.as_ref().is_some_and(|files| files.len() >= 300)
            || self.total_commits.is_some_and(|n| n >= 250)
    }

    pub(crate) fn into_base_comparison(self) -> BaseComparison {
        let status = match self.status.as_deref() {
            Some("identical") => ComparisonStatus::Identical,
            Some("ahead") => ComparisonStatus::Ahead,
            Some("behind") => ComparisonStatus::Behind,
            Some("diverged") => ComparisonStatus::Diverged,
            _ => ComparisonStatus::Unknown,
        };
        BaseComparison {
            status,
            truncated: self.truncated(),
            files: self.files(),
            texts: None,
        }
    }
}

impl PullNode {
    fn into_pull(self, repo: &str) -> LivePull {
        let (closing_issues, closing_issues_complete) =
            decode_closing_issues_connection(self.closing_issues_references.as_ref(), repo);
        LivePull {
            state: self
                .state
                .as_deref()
                .unwrap_or_default()
                .to_ascii_lowercase(),
            body: self.body,
            draft: self.is_draft,
            branch: self.head_ref_name,
            head_sha: self.head_ref_oid,
            base_sha: self.base_ref_oid.filter(|s| !s.is_empty()),
            base_ref_name: self.base_ref_name.filter(|s| !s.is_empty()),
            mergeable: match self.mergeable.as_deref() {
                Some("CONFLICTING") => MergeableLocal::Conflicting,
                Some("MERGEABLE") => MergeableLocal::Clean,
                _ => MergeableLocal::Unknown,
            },
            base_repo: self
                .base_repository
                .map(|r| r.name_with_owner)
                .filter(|s| !s.is_empty()),
            merge_commit: self
                .merge_commit
                .map(|commit| commit.oid)
                .filter(|s| !s.is_empty()),
            merged_at: self.merged_at.filter(|s| !s.is_empty()),
            updated_at: self
                .updated_at
                .as_deref()
                .and_then(parse_rfc3339_to_unix)
                .unwrap_or_default(),
            auto_merge: self.auto_merge_request.is_some(),
            closing_issues,
            closing_issues_complete,
        }
    }
}

impl GitHubGateway<'_> {
    pub(crate) async fn live_pull(&self, number: u64) -> ForemandResult<LivePull> {
        let node = self.pull_node(LIVE_PULL_QUERY, number).await?;
        Ok(self.parse_live_pull(&node))
    }

    /// Reads a pull request together with whether foremand may arm it without being asked to.
    pub(crate) async fn arming_pull(&self, number: u64) -> ForemandResult<(LivePull, DisarmState)> {
        let node = self.pull_node(ARMING_PULL_QUERY, number).await?;
        let live = self.parse_live_pull(&node);
        let disarm = if live.auto_merge {
            DisarmState::NotDisarmed
        } else {
            ArmingHistory::deserialize(&node).map_or(DisarmState::Unknown, |history| {
                history.disarm_state(&live.head_sha)
            })
        };
        Ok((live, disarm))
    }

    async fn pull_node(&self, query: &str, number: u64) -> ForemandResult<Value> {
        let mut data = self
            .repo_number_query(query, number, NumberedItem::PullRequest)
            .await?;
        data.pointer_mut("/repository/pullRequest")
            .map(Value::take)
            .filter(|node| !node.is_null())
            .ok_or_else(|| self.not_found("pull_request", number))
    }

    fn parse_live_pull(&self, node: &Value) -> LivePull {
        PullNode::deserialize(node)
            .unwrap_or_default()
            .into_pull(self.repo)
    }

    pub(crate) async fn pull_id(&self, pr: u64) -> ForemandResult<String> {
        let data = self
            .repo_number_query(PULL_ID_QUERY, pr, NumberedItem::PullRequest)
            .await?;
        response_at::<String>(&data, "/repository/pullRequest/id")
            .map(|id| id.trim().to_owned())
            .filter(|id| !id.is_empty())
            .ok_or_else(|| self.not_found("pull_request", pr))
    }

    pub(crate) async fn close_pull(&self, pr: u64) -> ForemandResult<PullWrite> {
        let pull = self
            .write(
                WriteMethod::Patch,
                &format!("pulls/{pr}"),
                Some(json!({ "state": "closed" })),
            )
            .await?;
        PullWrite::confirmed(
            "pull request close",
            &pull["updated_at"],
            &pull["head"]["sha"],
        )
    }

    async fn change_pull(
        &self,
        id: &str,
        mutation: &str,
        op: &str,
        mut variables: Value,
    ) -> ForemandResult<PullWrite> {
        variables["pullRequestId"] = json!(id);
        let pull = self
            .mutate_node(mutation, variables, op, "pullRequest")
            .await?;
        PullWrite::confirmed(op, &pull["updatedAt"], &pull["headRefOid"])
    }

    /// Takes the ID from [`Self::pull_id`], so an error here always comes from the mutation.
    pub(crate) async fn enable_auto_merge(
        &self,
        id: &str,
        head: &str,
        method: MergeMethod,
    ) -> ForemandResult<PullWrite> {
        self.change_pull(
            id,
            ENABLE_AUTO_MERGE,
            "enablePullRequestAutoMerge",
            json!({ "expectedHeadOid": head, "mergeMethod": method.as_str().to_ascii_uppercase() }),
        )
        .await
    }

    pub(crate) async fn disable_auto_merge(&self, pr: u64) -> ForemandResult<PullWrite> {
        self.change_pull(
            &self.pull_id(pr).await?,
            DISABLE_AUTO_MERGE,
            "disablePullRequestAutoMerge",
            json!({}),
        )
        .await
    }

    /// Takes the ID from [`Self::pull_id`], so an error here always comes from the mutation.
    pub(crate) async fn merge_pull(
        &self,
        id: &str,
        expected_head_oid: &str,
        method: MergeMethod,
    ) -> ForemandResult<PullWrite> {
        self.change_pull(
            id,
            MERGE_PULL_REQUEST,
            "mergePullRequest",
            json!({
                "expectedHeadOid": expected_head_oid,
                "mergeMethod": method.as_str().to_ascii_uppercase(),
            }),
        )
        .await
    }

    pub(crate) async fn mark_pull_ready(&self, pr: u64) -> ForemandResult<PullWrite> {
        self.change_pull(
            &self.pull_id(pr).await?,
            MARK_PR_READY,
            "markPullRequestReadyForReview",
            json!({}),
        )
        .await
    }

    pub(crate) async fn file_at_ref(
        &self,
        sha: &str,
        path: &str,
    ) -> ForemandResult<Option<String>> {
        let data = self
            .repo_query(
                FILE_AT_REF_QUERY,
                json!({ "expr": format!("{sha}:{path}") }),
            )
            .await?;
        if response_at(&data, "/repository/object/isTruncated") == Some(true) {
            return Ok(None);
        }
        Ok(response_at(&data, "/repository/object/text"))
    }

    pub(crate) async fn compare(&self, base: &str, head: &str) -> ForemandResult<Comparison> {
        let path = self.rest_path(&format!("compare/{base}...{head}?per_page=1"))?;
        match self.writer.rest_get(self.repo, &path).await {
            Ok(data) => Ok(Comparison::deserialize(data).unwrap_or_default()),
            Err(ForemandError::NotFound { .. }) => Ok(Comparison::not_found()),
            Err(ForemandError::GitHub(error)) if matches!(error.status_code(), Some(404 | 422)) => {
                Ok(Comparison::not_found())
            }
            Err(err) => Err(err),
        }
    }

    pub(crate) async fn commit_check_runs(&self, sha: &str) -> ForemandResult<Vec<CheckRun>> {
        self.list_commit_check_runs(sha, "").await
    }

    pub(crate) async fn all_commit_check_runs(&self, sha: &str) -> ForemandResult<Vec<CheckRun>> {
        self.list_commit_check_runs(sha, "?filter=all").await
    }

    pub(crate) async fn commit_statuses(&self, sha: &str) -> ForemandResult<Vec<CommitStatus>> {
        let path = self.rest_path(&format!("commits/{sha}/status"))?;
        let statuses = match self
            .writer
            .rest_get_paginated_envelope(self.repo, &path, "statuses")
            .await
        {
            Ok(statuses) => statuses,
            Err(ForemandError::GitHub(error)) if error.status_code() == Some(404) => {
                return Ok(Vec::new());
            }
            Err(error) => return Err(error),
        };
        statuses.into_iter().map(parse_commit_status).collect()
    }

    async fn list_commit_check_runs(
        &self,
        sha: &str,
        query: &str,
    ) -> ForemandResult<Vec<CheckRun>> {
        let path = self.rest_path(&format!("commits/{sha}/check-runs{query}"))?;
        let runs = self
            .writer
            .rest_get_paginated_envelope(self.repo, &path, "check_runs")
            .await?;
        Ok(decode_items(&runs).collect())
    }

    pub(crate) async fn pull_revision_at_head(
        &self,
        pr: u64,
        expected_head: &str,
    ) -> ForemandResult<Option<LivePullBase>> {
        let path = self.rest_path(&format!("pulls/{pr}"))?;
        let pull = self.writer.rest_get(self.repo, &path).await?;
        let incomplete = || incomplete_answer("pull request revision");
        let state = pull["state"].as_str().ok_or_else(incomplete)?;
        let head = pull["head"]["sha"].as_str().ok_or_else(incomplete)?;
        if state != "open" || !head.eq_ignore_ascii_case(expected_head) {
            return Ok(None);
        }
        let base_ref = pull["base"]["ref"].as_str().ok_or_else(incomplete)?;
        let base_sha = pull["base"]["sha"]
            .as_str()
            .and_then(validate_commit_sha)
            .filter(|sha| !is_zero_sha(sha))
            .ok_or_else(incomplete)?;
        Ok(Some(LivePullBase {
            base_ref: base_ref.to_owned(),
            base_sha,
        }))
    }

    pub(crate) async fn pull_base_ref_at_revision(
        &self,
        pr: u64,
        head: &str,
        base: &str,
    ) -> ForemandResult<Option<String>> {
        Ok(self
            .pull_revision_at_head(pr, head)
            .await?
            .filter(|live| live.base_sha.eq_ignore_ascii_case(base))
            .map(|live| live.base_ref))
    }

    pub(crate) async fn create_check_run(&self, payload: Value) -> ForemandResult<CheckRun> {
        let data = self
            .write(WriteMethod::Post, "check-runs", Some(payload))
            .await?;
        Ok(CheckRun::deserialize(data).unwrap_or_default())
    }

    pub(crate) async fn update_check_run(
        &self,
        check_run_id: u64,
        payload: Value,
    ) -> ForemandResult<CheckRun> {
        let data = self
            .write(
                WriteMethod::Patch,
                &format!("check-runs/{check_run_id}"),
                Some(payload),
            )
            .await?;
        Ok(CheckRun::deserialize(data).unwrap_or_default())
    }
}
