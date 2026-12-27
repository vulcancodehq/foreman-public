//! Reads of GitHub. Nothing here writes, although the broker's control-plane token could.

use foreman_contract::snapshot::{Issue, IssueMilestone, IssueState};
use foreman_github::{GitHubClient, PaginatedGetRequest, Priority, RequestOptions, SecretString};
use foreman_ipc::BrokerRpcClient;
use serde::Deserialize;
use serde_json::json;

use foreman_contract::sha256::sha256_hex;

use crate::error::{CoordError, CoordResult};
use crate::services::Sidecar;

const PER_PAGE: usize = 100;
/// GitHub lists at most 3000 files of a pull request.
const MAX_FILE_PAGES: usize = 30;
const MAX_PAGES: usize = 10;

#[derive(Deserialize)]
struct Token {
    token: SecretString,
}

#[derive(Deserialize)]
struct Named {
    name: String,
}

#[derive(Deserialize)]
struct WireMilestone {
    title: String,
    state: String,
}

#[derive(Deserialize)]
struct WireIssue {
    number: u64,
    title: String,
    #[serde(default)]
    body: Option<String>,
    state: String,
    #[serde(default)]
    labels: Option<Vec<Option<Named>>>,
    #[serde(default)]
    milestone: Option<WireMilestone>,
    #[serde(default, rename = "type")]
    issue_type: Option<Named>,
    #[serde(default)]
    pull_request: Option<serde_json::Value>,
}

#[derive(Debug, Clone)]
pub struct LiveIssue {
    pub issue: Issue,
    pub open: bool,
    /// SHA-256 of the body, as `foremand` computes it.
    pub revision: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Head {
    pub sha: String,
    #[serde(default, rename = "ref")]
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullClosingLinks {
    pub open: bool,
    pub head_sha: String,
    pub head_ref: String,
    pub updated_at: Option<String>,
    pub issues: Vec<u64>,
    pub complete: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Base {
    #[serde(rename = "ref")]
    pub name: String,
    #[serde(default)]
    pub sha: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Pull {
    pub number: u64,
    pub state: String,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub body: Option<String>,
    pub head: Head,
    pub base: Base,
    /// The auto-merge request, if one is armed. An answer without the field is refused.
    #[serde(deserialize_with = "nullable")]
    pub auto_merge: Option<serde_json::Value>,
    /// `null` while GitHub computes it.
    #[serde(default)]
    pub mergeable: Option<bool>,
    #[serde(default)]
    pub changed_files: Option<usize>,
    #[serde(default)]
    pub updated_at: Option<String>,
}

fn nullable<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<serde_json::Value>, D::Error> {
    Option::deserialize(deserializer)
}

impl Pull {
    pub fn is_open(&self) -> bool {
        self.state == "open"
    }

    pub fn is_armed(&self) -> bool {
        self.auto_merge.is_some()
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct PullFile {
    pub filename: String,
    pub status: String,
    #[serde(default)]
    changes: Option<u64>,
    #[serde(default)]
    pub previous_filename: Option<String>,
    /// Absent for a binary or an oversized file.
    #[serde(default)]
    pub patch: Option<String>,
}

impl PullFile {
    /// Whether the answer proves every change of the file: a patch with all its lines, or a rename
    /// that changes none.
    pub fn is_complete(&self) -> bool {
        let is_rename = self.status == "renamed";
        if self.previous_filename.is_none() && (is_rename || self.status == "copied") {
            return false;
        }
        match (&self.patch, self.changes) {
            (Some(patch), Some(changes)) => changed_lines(patch) == Some(changes),
            (None, Some(0)) => is_rename,
            _ => false,
        }
    }
}

fn hunk_lengths(header: &str) -> Option<(u64, u64)> {
    let (ranges, _) = header.strip_prefix("@@ -")?.split_once(" @@")?;
    let (old, new) = ranges.split_once(" +")?;
    let length = |range: &str| match range.split_once(',') {
        Some((_, length)) => length.parse().ok(),
        None => Some(1),
    };
    Some((length(old)?, length(new)?))
}

fn changed_lines(patch: &str) -> Option<u64> {
    let (mut old, mut new, mut changed) = (0_u64, 0_u64, 0);
    for line in patch.lines() {
        if line.starts_with('\\') {
            continue;
        }
        if (old, new) == (0, 0) {
            (old, new) = hunk_lengths(line)?;
            continue;
        }
        let kind = line.as_bytes().first()?;
        if matches!(kind, b' ' | b'-') {
            old = old.checked_sub(1)?;
        }
        if matches!(kind, b' ' | b'+') {
            new = new.checked_sub(1)?;
        }
        match kind {
            b' ' => {}
            b'+' | b'-' => changed += 1,
            _ => return None,
        }
    }
    ((old, new) == (0, 0) && changed > 0).then_some(changed)
}

#[derive(Debug, Clone, Deserialize)]
struct App {
    id: u64,
}

#[derive(Debug, Clone, Deserialize)]
struct WireCheck {
    id: u64,
    name: String,
    status: String,
    conclusion: Option<String>,
    app: Option<App>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub id: u64,
    pub name: String,
    pub app_id: Option<u64>,
    pub outcome: CheckOutcome,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckOutcome {
    Pending,
    Passed,
    /// Neutral or skipped, which satisfies a required check but approves nothing.
    Skipped,
    Failed,
}

pub struct GitHubReader {
    client: GitHubClient,
    broker: Sidecar<BrokerRpcClient>,
    repo: String,
}

fn options() -> RequestOptions {
    RequestOptions::with_priority(Priority::Normal)
}

impl GitHubReader {
    pub fn new(api_url: &str, broker: Sidecar<BrokerRpcClient>, repo: &str) -> CoordResult<Self> {
        Ok(Self {
            client: GitHubClient::builder().api_base_url(api_url).build()?,
            broker,
            repo: repo.to_owned(),
        })
    }

    async fn token(&self) -> CoordResult<SecretString> {
        let answer: Token = self
            .broker
            .get()?
            .call_typed_idempotent("broker.control_plane_token", json!({ "repo": self.repo }))
            .await?;
        Ok(answer.token)
    }

    fn path(&self, endpoint: &str) -> String {
        format!("/repos/{}/{endpoint}", self.repo)
    }

    async fn list<T: serde::de::DeserializeOwned>(
        &self,
        endpoint: &str,
        max_pages: usize,
    ) -> CoordResult<(Vec<T>, bool)> {
        let path = self.path(endpoint);
        let request = PaginatedGetRequest {
            base_path: &path,
            per_page: PER_PAGE,
            max_pages,
            options: options(),
        };
        let token = self.token().await?;
        Ok(self.client.get_paginated(&token, request).await?)
    }

    pub async fn issue(&self, number: u64) -> CoordResult<LiveIssue> {
        let path = self.path(&format!("issues/{number}"));
        let wire: WireIssue = self
            .client
            .get(&self.token().await?, &path, options())
            .await?;
        if wire.number != number || wire.pull_request.is_some() {
            return Err(CoordError::answer("GitHub", "a different issue"));
        }
        let raw_labels = wire
            .labels
            .ok_or_else(|| CoordError::answer("GitHub", "issue response missing labels"))?;
        let mut labels = Vec::with_capacity(raw_labels.len());
        for entry in raw_labels {
            let label = entry
                .ok_or_else(|| CoordError::answer("GitHub", "issue response had null label"))?;
            labels.push(label.name);
        }
        let body = wire.body.unwrap_or_default();
        Ok(LiveIssue {
            open: wire.state == "open",
            revision: sha256_hex(body.as_bytes()),
            issue: Issue {
                number,
                title: wire.title,
                body,
                issue_type: wire.issue_type.map(|kind| kind.name),
                labels,
                milestone: wire.milestone.map(|milestone| IssueMilestone {
                    title: milestone.title,
                    state: if milestone.state == "open" {
                        IssueState::Open
                    } else {
                        IssueState::Closed
                    },
                }),
                parent: None,
                sub_issues: Vec::new(),
                blocked_by: Vec::new(),
                hierarchy_complete: None,
                blockers_complete: None,
                selection_complete: None,
            },
        })
    }

    pub async fn pull(&self, number: u64) -> CoordResult<Pull> {
        let path = self.path(&format!("pulls/{number}"));
        let pull: Pull = self
            .client
            .get(&self.token().await?, &path, options())
            .await?;
        if pull.number != number {
            return Err(CoordError::answer("GitHub", "a different pull request"));
        }
        Ok(pull)
    }

    pub async fn open_pulls(&self) -> CoordResult<Vec<Pull>> {
        let (pulls, truncated) = self.list("pulls?state=open", MAX_PAGES).await?;
        if truncated {
            return Err(CoordError::answer("GitHub", "too many open pull requests"));
        }
        Ok(pulls)
    }

    /// Reads live GraphQL closing-issue links for a single pull request (invoked only for open
    /// armed pull requests when scoped PR-only protection is enabled).
    pub async fn closing_issues(&self, pr: u64) -> CoordResult<PullClosingLinks> {
        const QUERY: &str = "query($owner: String!, $repo: String!, $number: Int!) { repository(owner: $owner, name: $repo) { pullRequest(number: $number) { state headRefOid headRefName updatedAt closingIssuesReferences(first: 50) { pageInfo { hasNextPage } nodes { number repository { nameWithOwner } } } } } }";
        let (owner, name) = self
            .repo
            .split_once('/')
            .ok_or_else(|| CoordError::Config(format!("invalid repo {}", self.repo)))?;
        let token = self.token().await?;
        let vars = json!({ "owner": owner, "repo": name, "number": pr });
        let data: ClosingIssuesResponse =
            self.client.graphql(&token, QUERY, &vars, options()).await?;
        let node = data
            .repository
            .and_then(|repo| repo.pull_request)
            .ok_or_else(|| CoordError::answer("GitHub", "missing pull request in GraphQL reply"))?;
        Ok(node.into_links(&self.repo))
    }

    /// The changed files, or `None` if GitHub cut the list. Compare its length with
    /// [`Pull::changed_files`].
    pub async fn files(&self, pr: u64) -> CoordResult<Option<Vec<PullFile>>> {
        let endpoint = format!("pulls/{pr}/files");
        let (files, truncated): (Vec<PullFile>, bool) =
            self.list(&endpoint, MAX_FILE_PAGES).await?;
        Ok((!truncated && !files.is_empty()).then_some(files))
    }

    /// The latest run of each check of each app on a commit.
    pub async fn checks(&self, sha: &str) -> CoordResult<Vec<Check>> {
        #[derive(Deserialize)]
        struct Page {
            check_runs: Vec<WireCheck>,
        }
        let path = self.path(&format!("commits/{sha}/check-runs"));
        let request = PaginatedGetRequest {
            base_path: &path,
            per_page: PER_PAGE,
            max_pages: MAX_PAGES,
            options: options(),
        };
        let token = self.token().await?;
        let (runs, truncated) = self
            .client
            .get_paginated_envelope::<Page, WireCheck, _>(&token, request, |page| page.check_runs)
            .await?;
        if truncated {
            return Err(CoordError::answer("GitHub", "too many check runs"));
        }
        Ok(latest_checks(runs))
    }

    /// The latest commit status of each context, for checks that are no check runs.
    pub async fn statuses(&self, sha: &str) -> CoordResult<Vec<Check>> {
        #[derive(Deserialize)]
        struct Status {
            id: u64,
            context: String,
            state: String,
        }
        let endpoint = format!("commits/{sha}/statuses");
        let (statuses, truncated): (Vec<Status>, bool) = self.list(&endpoint, MAX_PAGES).await?;
        if truncated {
            return Err(CoordError::answer("GitHub", "too many commit statuses"));
        }
        let checks = statuses.into_iter().map(|status| Check {
            id: status.id,
            name: status.context,
            app_id: None,
            outcome: match status.state.as_str() {
                "success" => CheckOutcome::Passed,
                "pending" => CheckOutcome::Pending,
                _ => CheckOutcome::Failed,
            },
        });
        Ok(keep_latest(checks))
    }
}

fn latest_checks(runs: Vec<WireCheck>) -> Vec<Check> {
    keep_latest(runs.into_iter().map(|run| Check {
        id: run.id,
        name: run.name,
        app_id: run.app.map(|app| app.id),
        outcome: match (run.status.as_str(), run.conclusion.as_deref()) {
            ("completed", Some("success")) => CheckOutcome::Passed,
            ("completed", Some("neutral" | "skipped")) => CheckOutcome::Skipped,
            ("completed", _) => CheckOutcome::Failed,
            _ => CheckOutcome::Pending,
        },
    }))
}

fn keep_latest(checks: impl Iterator<Item = Check>) -> Vec<Check> {
    let mut latest: Vec<Check> = Vec::new();
    for check in checks {
        match latest
            .iter_mut()
            .find(|known| known.name == check.name && known.app_id == check.app_id)
        {
            Some(known) if known.id < check.id => *known = check,
            Some(_) => {}
            None => latest.push(check),
        }
    }
    latest
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClosingIssuesResponse {
    repository: Option<ClosingRepoNode>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClosingRepoNode {
    pull_request: Option<ClosingPullNode>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClosingPullNode {
    state: String,
    head_ref_oid: String,
    #[serde(default)]
    head_ref_name: String,
    #[serde(default)]
    updated_at: Option<String>,
    closing_issues_references: Option<ClosingRefs>,
}

impl ClosingPullNode {
    fn into_links(self, repo: &str) -> PullClosingLinks {
        let open = self.state.eq_ignore_ascii_case("open");
        let Some(refs) = self.closing_issues_references else {
            return PullClosingLinks {
                open,
                head_sha: self.head_ref_oid,
                head_ref: self.head_ref_name,
                updated_at: self.updated_at,
                issues: Vec::new(),
                complete: false,
            };
        };
        let mut complete = !refs.page_info.has_next_page;
        let mut issues = Vec::new();
        for item in refs.nodes {
            let Some(issue) = item else {
                complete = false;
                continue;
            };
            let Some(repo_name) = issue
                .repository
                .map(|r| r.name_with_owner)
                .filter(|name| !name.is_empty())
            else {
                complete = false;
                continue;
            };
            if issue.number == 0 {
                complete = false;
                continue;
            }
            if repo_name.eq_ignore_ascii_case(repo) {
                issues.push(issue.number);
            }
        }
        issues.sort_unstable();
        issues.dedup();
        PullClosingLinks {
            open,
            head_sha: self.head_ref_oid,
            head_ref: self.head_ref_name,
            updated_at: self.updated_at,
            issues,
            complete,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClosingRefs {
    page_info: ClosingPageInfo,
    nodes: Vec<Option<ClosingIssueRefNode>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClosingPageInfo {
    has_next_page: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClosingIssueRefNode {
    number: u64,
    repository: Option<ClosingRepoName>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClosingRepoName {
    name_with_owner: String,
}
