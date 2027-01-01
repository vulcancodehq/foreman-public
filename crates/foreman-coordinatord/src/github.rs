//! Reads of GitHub. Nothing here writes, although the broker's control-plane token could.

use chrono::{DateTime, SecondsFormat, Utc};
use foreman_contract::check::{IssueComment, decode_issue_comments};
use foreman_contract::pr_attention::decode_closing_issues_connection;
use foreman_contract::snapshot::{Issue, IssueMilestone, IssueState};
use foreman_github::{GitHubClient, PaginatedGetRequest, Priority, RequestOptions, SecretString};
use foreman_ipc::BrokerRpcClient;
use serde::Deserialize;
use serde_json::json;
use url::form_urlencoded;

use foreman_contract::sha256::sha256_hex;

use crate::config::ExtraRequiredCheck;
use crate::error::{CoordError, CoordResult};
use crate::services::Sidecar;

const PER_PAGE: usize = 100;
/// GitHub lists at most 3000 files of a pull request.
const MAX_FILE_PAGES: usize = 30;
const MAX_PAGES: usize = 10;
const MAX_TITLE_BYTES: usize = 200;
const MAX_SUMMARY_BYTES: usize = 1_000;
/// A performance receipt fills at most 7,680 bytes and is unreadable if it is cut.
const MAX_RECEIPT_SUMMARY_BYTES: usize = 8_192;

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

/// An issue or pull request, as far as it decides whether a check may comment on it.
#[derive(Debug, Clone, Deserialize)]
pub struct Thread {
    number: u64,
    state: String,
    locked: bool,
    comments: usize,
    body: Option<String>,
    #[serde(default)]
    pull_request: Option<serde_json::Value>,
}

impl Thread {
    pub fn body(&self) -> &str {
        self.body.as_deref().unwrap_or_default()
    }

    /// Whether [`GitHubReader::issue_comments`] can read every comment at once.
    pub fn fits_full_scan(&self) -> bool {
        self.comments <= MAX_PAGES * PER_PAGE
    }

    pub fn comment_refusal(&self) -> Option<&'static str> {
        if self.pull_request.is_some() {
            Some("is a pull request")
        } else if self.state != "open" {
            Some("is not open")
        } else if self.locked {
            Some("is locked")
        } else {
            None
        }
    }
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
    #[serde(default)]
    output: serde_json::Value,
}

/// Untrusted text of a check run, cut to a bounded length.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckOutput {
    pub title: Option<String>,
    pub summary: Option<String>,
    /// Whether GitHub has more of the summary than `summary` holds.
    pub is_summary_cut: bool,
}

impl CheckOutput {
    fn from_wire(output: &serde_json::Value, max_summary: usize) -> Option<Self> {
        let text = |key: &str| output.get(key)?.as_str();
        let summary = text("summary");
        output.is_object().then(|| Self {
            title: text("title").map(|title| bounded(title, MAX_TITLE_BYTES)),
            summary: summary.map(|summary| bounded(summary, max_summary)),
            is_summary_cut: summary.is_some_and(|summary| summary.len() > max_summary),
        })
    }
}

/// The longest prefix of `text` that has at most `max_bytes` bytes and cuts no character.
pub(crate) fn bounded(text: &str, max_bytes: usize) -> String {
    text[..text.floor_char_boundary(max_bytes)].to_owned()
}

/// Where a check comes from. GitHub numbers check runs and commit statuses independently.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckSource {
    Run,
    Status,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub source: CheckSource,
    pub id: u64,
    pub name: String,
    pub app_id: Option<u64>,
    pub outcome: CheckOutcome,
    pub conclusion: Option<String>,
    pub output: Option<CheckOutput>,
}

impl Check {
    fn from_run(run: WireCheck, max_summary: usize) -> Self {
        Self {
            source: CheckSource::Run,
            id: run.id,
            name: run.name,
            app_id: run.app.map(|app| app.id),
            outcome: match (run.status.as_str(), run.conclusion.as_deref()) {
                ("completed", Some("success")) => CheckOutcome::Passed,
                ("completed", Some("neutral" | "skipped")) => CheckOutcome::Skipped,
                ("completed", _) => CheckOutcome::Failed,
                _ => CheckOutcome::Pending,
            },
            output: CheckOutput::from_wire(&run.output, max_summary),
            conclusion: run.conclusion,
        }
    }

    /// Names this run or status apart from every other one.
    pub fn identity(&self) -> String {
        match self.source {
            CheckSource::Run => format!("run-{}", self.id),
            CheckSource::Status => format!("status-{}", self.id),
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.conclusion.as_deref() == Some("cancelled")
    }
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

    /// Reads an issue with the `ETag` of the last read. The second value tells whether it changed.
    pub async fn thread(&self, number: u64) -> CoordResult<(Thread, bool)> {
        let path = self.path(&format!("issues/{number}"));
        let token = self.token().await?;
        let answer = self
            .client
            .get_conditional(&token, &path, options())
            .await?;
        let has_changed = !answer.is_not_modified();
        let thread: Thread = answer.into_inner();
        if thread.number != number {
            return Err(CoordError::answer("GitHub", "a different issue"));
        }
        Ok((thread, has_changed))
    }

    /// Every comment of an issue, or those that changed at or after `since`. Fails if GitHub has more
    /// than the read can hold or if one is malformed.
    pub async fn issue_comments(
        &self,
        number: u64,
        since: Option<DateTime<Utc>>,
    ) -> CoordResult<Vec<IssueComment>> {
        let mut endpoint = format!("issues/{number}/comments");
        if let Some(since) = since {
            let since = since.to_rfc3339_opts(SecondsFormat::Secs, true);
            let mut query = form_urlencoded::Serializer::new(String::new());
            endpoint = format!("{endpoint}?{}", query.append_pair("since", &since).finish());
        }
        let (comments, truncated) = self.list(&endpoint, MAX_PAGES).await?;
        if truncated {
            return Err(CoordError::answer("GitHub", "too many issue comments"));
        }
        decode_issue_comments(&comments).map_err(|error| CoordError::answer("GitHub", error))
    }

    /// Reads one object of the repository for a probe.
    pub async fn object(&self, endpoint: &str) -> CoordResult<serde_json::Value> {
        let token = self.token().await?;
        let path = self.path(endpoint);
        Ok(self.client.get(&token, &path, options()).await?)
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
        let data: serde_json::Value = self.client.graphql(&token, QUERY, &vars, options()).await?;
        let node = data
            .get("repository")
            .and_then(|repo| repo.get("pullRequest"))
            .and_then(serde_json::Value::as_object)
            .ok_or_else(|| CoordError::answer("GitHub", "missing pull request in GraphQL reply"))?;
        let (issues, complete) =
            decode_closing_issues_connection(node.get("closingIssuesReferences"), &self.repo);
        let str_field = |key: &str| {
            node.get(key)
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        Ok(PullClosingLinks {
            open: str_field("state").eq_ignore_ascii_case("open"),
            head_sha: str_field("headRefOid"),
            head_ref: str_field("headRefName"),
            updated_at: node
                .get("updatedAt")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
            issues,
            complete,
        })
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
        let endpoint = format!("commits/{sha}/check-runs");
        let runs = self.check_runs(&endpoint, MAX_SUMMARY_BYTES).await?;
        Ok(keep_latest(runs.into_iter()))
    }

    /// Every run of one check of one app on a commit, newest first, with summaries that are long
    /// enough for a performance receipt.
    pub async fn runs_of(
        &self,
        sha: &str,
        required: &ExtraRequiredCheck,
    ) -> CoordResult<Vec<Check>> {
        let query = form_urlencoded::Serializer::new(String::new())
            .append_pair("check_name", &required.name)
            .append_pair("app_id", &required.app_id.to_string())
            .append_pair("filter", "all")
            .finish();
        let endpoint = format!("commits/{sha}/check-runs?{query}");
        let mut runs = self
            .check_runs(&endpoint, MAX_RECEIPT_SUMMARY_BYTES)
            .await?;
        runs.retain(|run| required.matches(run));
        runs.sort_by_key(|run| std::cmp::Reverse(run.id));
        Ok(runs)
    }

    async fn check_runs(&self, endpoint: &str, max_summary: usize) -> CoordResult<Vec<Check>> {
        #[derive(Deserialize)]
        struct Page {
            check_runs: Vec<WireCheck>,
        }
        let path = self.path(endpoint);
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
        let runs = runs.into_iter();
        Ok(runs.map(|run| Check::from_run(run, max_summary)).collect())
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
            source: CheckSource::Status,
            id: status.id,
            name: status.context,
            app_id: None,
            outcome: match status.state.as_str() {
                "success" => CheckOutcome::Passed,
                "pending" => CheckOutcome::Pending,
                _ => CheckOutcome::Failed,
            },
            conclusion: None,
            output: None,
        });
        Ok(keep_latest(checks))
    }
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
