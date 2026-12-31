use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use foreman_git::RepoSlug;
use foreman_github::{GitHubError, PaginatedGetRequest, RequestOptions};
use foreman_protocol::RpcError;
use secrecy::SecretString;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{JobFailure, ReviewerService};
use crate::comparison::{
    ComparisonOutcome, JobComparisonAnchor, PerformanceCheckRun, PrComparisonSnapshot, StaleReason,
    confirm_comparison,
};
use crate::rpc::{
    ERR_BACKEND_ERROR, ERR_BROKER_ERROR, ERR_GITHUB_ERROR, ERR_INCOMPLETE_REVIEW, ERR_INTERNAL,
    ERR_SCOPE_MISMATCH, ERR_TIMEOUT, ERR_WORKSPACE_ERROR,
};
use crate::store::{
    DAEMON_RESTARTED, DAEMON_RESTARTED_MESSAGE, FindingCategory, JobState, ReviewFinding,
    ReviewJobRecord, ReviewVerdict,
};

const PAIR_REVIEW_CHECK: &str = "Pair review";
const FILE_AT_REF_QUERY: &str = "query($owner: String!, $repo: String!, $expr: String!) { repository(owner: $owner, name: $repo) { object(expression: $expr) { ... on Blob { text isTruncated } } } }";
pub(super) const CHECK_FINALIZE_WAIT: Duration = Duration::from_secs(2);
const MAX_CHECK_RUN_PAGES: usize = 5;
const MAX_FINAL_PR_READS: usize = 4;
pub(crate) const MAX_GITHUB_TEXT_BYTES: usize = 65_000;
pub(crate) const MAX_TITLE_BYTES: usize = 300;
const MAX_ADVISORIES_BYTES: usize = 8_000;
const MAX_ADVISORY_DETAIL_BYTES: usize = 1_000;

pub(super) struct PullHead {
    pub(super) sha: String,
    pub(super) branch: String,
    pub(super) is_cross_repository: bool,
}

pub(super) struct CheckOutput<'a> {
    pub(super) title: &'a str,
    pub(super) summary: &'a str,
    pub(super) text: &'a str,
}

pub(super) struct CheckWrite<'a> {
    /// `None` keeps the check open.
    pub(super) conclusion: Option<&'static str>,
    pub(super) output: CheckOutput<'a>,
}

impl CheckWrite<'_> {
    fn body(&self) -> Value {
        let mut body = json!({ "status": "in_progress", "output": check_output(&self.output) });
        if let Some(conclusion) = self.conclusion {
            body["status"] = json!("completed");
            body["conclusion"] = json!(conclusion);
        }
        body
    }
}

impl ReviewerService {
    pub(super) async fn fetch_default_branch_declaration(
        &self,
        token: &SecretString,
        repo: &str,
        default_branch: &str,
    ) -> Result<Option<String>, GitHubError> {
        let Some((owner, name)) = repo.split_once('/') else {
            return Ok(None);
        };
        let data: Value = self
            .github
            .graphql(
                token,
                FILE_AT_REF_QUERY,
                &json!({
                    "owner": owner,
                    "repo": name,
                    "expr": format!("{default_branch}:.github/foreman.yml"),
                }),
                RequestOptions::default(),
            )
            .await?;
        if data
            .pointer("/repository/object/isTruncated")
            .and_then(Value::as_bool)
            == Some(true)
        {
            return Ok(None);
        }
        Ok(data
            .pointer("/repository/object/text")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned))
    }

    pub(super) async fn fetch_pull_head(
        &self,
        token: &SecretString,
        repo: &str,
        pr: u64,
    ) -> Result<PullHead, GitHubError> {
        #[derive(Deserialize)]
        struct Repo {
            full_name: String,
        }
        #[derive(Deserialize)]
        struct Head {
            sha: String,
            #[serde(rename = "ref")]
            branch: String,
            /// `null` once a fork is deleted.
            repo: Option<Repo>,
        }
        #[derive(Deserialize)]
        struct Base {
            repo: Repo,
        }
        #[derive(Deserialize)]
        struct Pull {
            head: Head,
            base: Base,
        }
        let Pull { head, base }: Pull = self
            .github
            .get(
                token,
                &format!("/repos/{repo}/pulls/{pr}"),
                RequestOptions::default(),
            )
            .await?;
        Ok(PullHead {
            sha: head.sha,
            branch: head.branch,
            is_cross_repository: head
                .repo
                .is_none_or(|repo| !repo.full_name.eq_ignore_ascii_case(&base.repo.full_name)),
        })
    }

    pub(super) async fn confirm_current_comparison(
        &self,
        token: &SecretString,
        (slug, pr): (&RepoSlug, u64),
        (mirror_path, anchor): (&Path, &JobComparisonAnchor),
    ) -> Result<PrComparisonSnapshot, JobFailure> {
        let current = self.fetch_final_pr(token, slug, pr, anchor).await?;
        let compared = self
            .compare_commits(mirror_path.to_owned(), anchor.clone(), current.clone())
            .await?;
        match compared {
            ComparisonOutcome::Stale(reason) => {
                Err(JobFailure::stale(format_stale_reason(pr, &reason)))
            }
            ComparisonOutcome::Valid { .. } => Ok(current),
        }
    }

    pub(super) async fn compare_commits(
        &self,
        mirror_path: PathBuf,
        anchor: JobComparisonAnchor,
        current: PrComparisonSnapshot,
    ) -> Result<ComparisonOutcome, JobFailure> {
        let oracle = self.oracle.clone();
        tokio::task::spawn_blocking(move || {
            confirm_comparison(&oracle, &mirror_path, &anchor, &current)
        })
        .await
        .map_err(|e| JobFailure::failed(ERR_INTERNAL, e.to_string()))?
        .map_err(|e| JobFailure::failed(ERR_WORKSPACE_ERROR, e.to_string()))
    }

    async fn fetch_final_pr(
        &self,
        token: &SecretString,
        slug: &RepoSlug,
        pr: u64,
        anchor: &JobComparisonAnchor,
    ) -> Result<PrComparisonSnapshot, JobFailure> {
        let repo = slug.canonical();
        let mut available = anchor.base_sha.clone();
        for _ in 0..MAX_FINAL_PR_READS {
            let current = self.fetch_pr_comparison(token, repo.as_str(), pr).await?;
            ensure_pr_matches(&current, &anchor.head_sha, &anchor.base_ref_name)?;
            if current.base_sha.eq_ignore_ascii_case(&available) {
                return Ok(current);
            }
            self.workspaces
                .ensure_commit_in_mirror(slug, pr, &current.base_sha, Some(token))
                .await
                .map_err(|e| JobFailure::failed(ERR_WORKSPACE_ERROR, e.to_string()))?;
            available = current.base_sha;
        }
        Err(JobFailure::stale(format!("PR #{pr} base keeps moving")))
    }

    pub(super) async fn fetch_pr_comparison(
        &self,
        token: &SecretString,
        repo: &str,
        pr: u64,
    ) -> Result<PrComparisonSnapshot, JobFailure> {
        Ok(self.fetch_pull(token, repo, pr).await?.0)
    }

    pub(super) async fn fetch_pull(
        &self,
        token: &SecretString,
        repo: &str,
        pr: u64,
    ) -> Result<(PrComparisonSnapshot, Vec<String>), JobFailure> {
        #[derive(Deserialize)]
        struct RefObj {
            sha: String,
            #[serde(rename = "ref")]
            ref_name: String,
        }
        #[derive(Deserialize)]
        struct Label {
            name: String,
        }
        #[derive(Deserialize)]
        struct PullObj {
            head: RefObj,
            base: RefObj,
            #[serde(default)]
            labels: Vec<Label>,
        }
        let pull: PullObj = self
            .github
            .get(
                token,
                &format!("/repos/{repo}/pulls/{pr}"),
                RequestOptions::default(),
            )
            .await
            .map_err(|e| JobFailure::failed(ERR_GITHUB_ERROR, e.to_string()))?;
        self.observe_pull_head(repo, pr, &pull.head.sha);
        let snapshot = PrComparisonSnapshot {
            repo: repo.to_owned(),
            pr_number: pr,
            head_sha: pull.head.sha.to_ascii_lowercase(),
            base_sha: pull.base.sha.to_ascii_lowercase(),
            base_ref_name: pull.base.ref_name,
        };
        Ok((snapshot, pull.labels.into_iter().map(|l| l.name).collect()))
    }

    pub(super) async fn fetch_head_performance_check_runs(
        &self,
        repo: &str,
        head_sha: &str,
    ) -> Result<Vec<PerformanceCheckRun>, RpcError> {
        #[derive(Deserialize)]
        struct GhApp {
            id: u64,
        }
        #[derive(Deserialize)]
        struct GhOut {
            summary: Option<String>,
        }
        #[derive(Deserialize)]
        struct GhRun {
            id: u64,
            name: String,
            head_sha: String,
            status: String,
            conclusion: Option<String>,
            app: Option<GhApp>,
            output: Option<GhOut>,
        }
        #[derive(Deserialize)]
        struct GhRuns {
            check_runs: Vec<GhRun>,
        }
        let tok = self
            .broker
            .reviewer_token(repo)
            .await
            .map_err(|e| RpcError::new(ERR_BROKER_ERROR, e.to_string()))?;

        let path = format!(
            "/repos/{repo}/commits/{head_sha}/check-runs?check_name=Performance%20evidence&filter=latest"
        );
        let (runs, truncated) = self
            .github
            .get_paginated_envelope::<GhRuns, GhRun, _>(
                &tok.token,
                PaginatedGetRequest {
                    base_path: &path,
                    per_page: 100,
                    max_pages: MAX_CHECK_RUN_PAGES,
                    options: RequestOptions::default(),
                },
                |resp| resp.check_runs,
            )
            .await
            .map_err(|e| RpcError::new(ERR_GITHUB_ERROR, e.to_string()))?;
        if truncated {
            return Err(RpcError::new(
                ERR_GITHUB_ERROR,
                format!("performance check-runs pagination exceeded {MAX_CHECK_RUN_PAGES} pages"),
            ));
        }
        Ok(runs
            .into_iter()
            .map(|r| PerformanceCheckRun {
                id: r.id,
                name: r.name,
                head_sha: r.head_sha,
                status: r.status,
                conclusion: r.conclusion,
                app_id: r.app.map(|a| a.id),
                summary: r.output.and_then(|o| o.summary),
            })
            .collect())
    }

    pub(super) async fn fetch_commentable_lines(
        &self,
        token: &SecretString,
        repo: &str,
        anchor: &JobComparisonAnchor,
    ) -> HashMap<String, HashSet<u32>> {
        #[derive(Deserialize)]
        struct ChangedFile {
            filename: String,
            patch: Option<String>,
        }
        #[derive(Deserialize)]
        struct Comparison {
            files: Vec<ChangedFile>,
        }
        let compared = self
            .github
            .get::<Comparison>(
                token,
                &format!(
                    "/repos/{repo}/compare/{}...{}",
                    anchor.merge_base_sha, anchor.head_sha
                ),
                RequestOptions::default(),
            )
            .await;
        let files = match compared {
            Ok(comparison) => comparison.files,
            Err(error) => {
                tracing::warn!(%repo, %error, "no diff lines for inline comments");
                return HashMap::new();
            }
        };
        files
            .into_iter()
            .map(|f| {
                (
                    f.filename,
                    patch_new_lines(f.patch.as_deref().unwrap_or("")),
                )
            })
            .collect()
    }

    pub(super) async fn post_review(
        &self,
        token: &SecretString,
        (repo, pr): (&str, u64),
        head_sha: &str,
        (verdict, body, comments): (ReviewVerdict, &str, &[Value]),
    ) -> Result<Option<String>, GitHubError> {
        let rev: Value = self
            .github
            .post(
                token,
                &format!("/repos/{repo}/pulls/{pr}/reviews"),
                &json!({ "commit_id": head_sha, "body": body, "event": verdict.github_review_event(), "comments": comments }),
                RequestOptions::default(),
            )
            .await?;
        Ok(rev
            .get("html_url")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned))
    }

    /// Returns `false` when GitHub refuses to reopen the run, which it answers with 422 once the run is
    /// completed.
    pub(super) async fn update_check(
        &self,
        token: &SecretString,
        (repo, id): (&str, u64),
        check: &CheckWrite<'_>,
    ) -> Result<bool, GitHubError> {
        let path = format!("/repos/{repo}/check-runs/{id}");
        let (body, options) = (check.body(), RequestOptions::default());
        match self.github.patch(token, &path, &body, options).await {
            Err(error) if check.conclusion.is_none() && is_unprocessable(&error) => Ok(false),
            updated => updated.map(|_: Value| true),
        }
    }

    pub(super) async fn create_check(
        &self,
        token: &SecretString,
        (repo, head_sha): (&str, &str),
        job_id: Option<&str>,
        check: &CheckWrite<'_>,
    ) -> Result<u64, GitHubError> {
        #[derive(Deserialize)]
        struct CheckRun {
            id: u64,
        }
        let mut body = check.body();
        body["name"] = json!(PAIR_REVIEW_CHECK);
        body["head_sha"] = json!(head_sha);
        if let Some(job_id) = job_id {
            body["external_id"] = json!(job_id);
        }
        let path = format!("/repos/{repo}/check-runs");
        let options = RequestOptions::default();
        let created: CheckRun = self.github.post(token, &path, &body, options).await?;
        Ok(created.id)
    }

    /// Completes the check of a job that a restart interrupted and that belongs to no panel.
    pub(super) async fn fail_orphaned_check(&self, job: &ReviewJobRecord, check_run_id: u64) {
        let title = format!("{PAIR_REVIEW_CHECK} round {}: failed", job.round);
        let summary = incomplete_job_details(job);
        let result = tokio::time::timeout(CHECK_FINALIZE_WAIT, async {
            let token = self
                .broker
                .reviewer_token(&job.repo)
                .await
                .map_err(|e| e.to_string())?;
            let check = CheckWrite {
                conclusion: Some("failure"),
                output: CheckOutput {
                    title: title.as_str(),
                    summary: summary.as_str(),
                    text: "",
                },
            };
            self.update_check(&token.token, (&job.repo, check_run_id), &check)
                .await
                .map_err(|e| e.to_string())
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
        if let Err(error) = result {
            tracing::warn!(repo = %job.repo, job_id = %job.job_id, check_run_id, %error, "could not finalize the Pair review check");
        }
    }
}

/// Failure messages can hold private diagnostics, so a failed job shows only its code.
pub(super) fn incomplete_job_details(job: &ReviewJobRecord) -> String {
    let code = job.error_code.as_deref().unwrap_or_default();
    let details = match job.state {
        JobState::Failed => failed_check_details(code),
        _ => job.error_message.as_deref().unwrap_or_default(),
    };
    format!("{code}: {details}")
}

fn failed_check_details(code: &str) -> &'static str {
    match code {
        DAEMON_RESTARTED => DAEMON_RESTARTED_MESSAGE,
        ERR_BACKEND_ERROR => "The review backend failed.",
        ERR_BROKER_ERROR => "The reviewer could not retrieve a required token or credential.",
        ERR_GITHUB_ERROR => "A GitHub request failed during the review.",
        ERR_INCOMPLETE_REVIEW => "The reviewer did not complete the review.",
        ERR_SCOPE_MISMATCH => "The selected review scope no longer applies.",
        ERR_TIMEOUT => "The review backend timed out.",
        ERR_WORKSPACE_ERROR => "A review workspace operation failed.",
        _ => "The reviewer could not finish the job.",
    }
}

fn check_output(output: &CheckOutput<'_>) -> Value {
    let mut body = json!({
        "title": clip(output.title, MAX_TITLE_BYTES),
        "summary": clip(output.summary, MAX_GITHUB_TEXT_BYTES),
    });
    if !output.text.is_empty() {
        body["text"] = json!(clip(output.text, MAX_GITHUB_TEXT_BYTES));
    }
    body
}

fn is_unprocessable(error: &GitHubError) -> bool {
    matches!(error.root_cause(), GitHubError::Api { status: 422, .. })
}

pub(crate) fn was_refused(error: &GitHubError) -> bool {
    match error.root_cause() {
        GitHubError::Api { status, .. } => {
            (400..500).contains(status) && !matches!(status, 408 | 499)
        }
        GitHubError::Unauthorized { .. }
        | GitHubError::NotFound { .. }
        | GitHubError::InvalidConfig(_)
        | GitHubError::InvalidUrl(_)
        | GitHubError::RateLimited { .. }
        | GitHubError::SecondaryRateLimited { .. }
        | GitHubError::Jwt(_) => true,
        GitHubError::Transport(_)
        | GitHubError::Json(_)
        | GitHubError::GraphQl { .. }
        | GitHubError::GraphQlEmptyData
        | GitHubError::InvalidTokenResponse(_)
        | GitHubError::InvalidAppResponse(_)
        | GitHubError::Shared(_) => false,
    }
}

pub(crate) fn clip(text: &str, max_bytes: usize) -> &str {
    &text[..text.floor_char_boundary(max_bytes)]
}

fn patch_new_lines(patch: &str) -> HashSet<u32> {
    let mut lines = HashSet::new();
    let mut next = None;
    for row in patch.lines() {
        if let Some(header) = row.strip_prefix("@@ ") {
            next = header
                .split_once('+')
                .and_then(|(_, new)| new.split([',', ' ']).next())
                .and_then(|start| start.parse::<u32>().ok());
        } else if let Some(line) = next.as_mut()
            && row.starts_with(['+', ' '])
        {
            lines.insert(*line);
            *line += 1;
        }
    }
    lines
}

/// A finding listed in the review body: one line that is never cut, and its text.
pub(super) struct BodyEntry {
    head: String,
    detail: String,
}

impl BodyEntry {
    fn new(head: String, detail: &str) -> Self {
        Self {
            head,
            detail: detail.replace('\n', "\n  "),
        }
    }

    fn render(&self, detail_max: usize) -> String {
        if detail_max == 0 {
            return format!("\n\n{}", self.head);
        }
        format!("\n\n{}\n\n  {}", self.head, clip(&self.detail, detail_max))
    }
}

fn advisories_section(advisories: &[BodyEntry]) -> String {
    if advisories.is_empty() {
        return String::new();
    }
    let mut section = "\n\n### Advisories (non-blocking)".to_owned();
    for (index, advisory) in advisories.iter().enumerate() {
        let entry = advisory.render(MAX_ADVISORY_DETAIL_BYTES);
        if section.len() + entry.len() > MAX_ADVISORIES_BYTES {
            let dropped = advisories.len() - index;
            section.push_str(&format!("\n\n{dropped} more advisories did not fit."));
            break;
        }
        section.push_str(&entry);
    }
    section
}

pub(super) fn review_body(
    heading: &str,
    summary: &str,
    entries: &[BodyEntry],
    advisories: &[BodyEntry],
    footer: &str,
) -> String {
    let advisories = advisories_section(advisories);
    let render = |summary_max: usize, detail_max: usize, shown: usize| {
        let mut body = format!("{heading}\n\n{}", clip(summary, summary_max));
        if shown > 0 {
            body.push_str("\n\n### Findings without an inline diff location");
        }
        for entry in &entries[..shown] {
            body.push_str(&entry.render(detail_max));
        }
        if shown < entries.len() {
            let dropped = entries.len() - shown;
            body.push_str(&format!("\n\n{dropped} more findings did not fit."));
        }
        body + &advisories + "\n\n" + footer
    };
    for (summary_max, detail_max) in [(usize::MAX, usize::MAX), (30_000, 4_000), (30_000, 400)] {
        let body = render(summary_max, detail_max, entries.len());
        if body.len() <= MAX_GITHUB_TEXT_BYTES {
            return body;
        }
    }
    let mut used = 0;
    let shown = entries
        .iter()
        .take_while(|entry| {
            used += entry.head.len() + 2;
            used <= 45_000
        })
        .count();
    render(10_000usize.saturating_sub(advisories.len()), 0, shown)
}

pub(super) struct PlacedFindings {
    pub(super) comments: Vec<Value>,
    pub(super) unplaced: Vec<BodyEntry>,
    pub(super) advisories: Vec<BodyEntry>,
}

/// Splits findings into inline review comments and body entries. GitHub rejects the whole review
/// when one comment is outside the diff, so anything not known to be commentable goes in the body.
/// Findings that do not request changes are advisories, which always go in the body.
pub(super) fn place_findings(
    findings: &[ReviewFinding],
    commentable: &HashMap<String, HashSet<u32>>,
) -> PlacedFindings {
    let (mut comments, mut unplaced, mut advisories) = (Vec::new(), Vec::new(), Vec::new());
    for f in findings {
        let blocks = f.severity.requests_changes();
        let kind = match f.category {
            FindingCategory::Defect => "",
            FindingCategory::Divergence => "Divergence from filed intent: ",
        };
        let title = format!("{kind}{}", clip(&f.title, MAX_TITLE_BYTES));
        let again = if f.previous.is_some() {
            ", raised again"
        } else {
            ""
        };
        let label = format!("{}{again}", f.severity.as_str());
        match (f.path.as_deref(), f.line) {
            (Some(path), Some(line))
                if blocks && commentable.get(path).is_some_and(|l| l.contains(&line)) =>
            {
                let body = format!(
                    "{}\n**{label}: {title}**\n\n{}",
                    finding_marker(&f.id),
                    f.body
                );
                comments.push(json!({
                    "path": path,
                    "line": line,
                    "side": "RIGHT",
                    "body": clip(&body, MAX_GITHUB_TEXT_BYTES),
                }));
            }
            (path, line) => {
                // The location precedes the title, whose own backticks could otherwise pair with it.
                // A backtick or newline in a contributor's file name would end the code span.
                let path = path.map(|p| clip(p, 1_000).replace(['`', '\n', '\r'], "?"));
                let place = match (path, line) {
                    (Some(path), Some(line)) => format!(" (`{path}:{line}`)"),
                    (Some(path), None) => format!(" (`{path}`)"),
                    (None, _) => String::new(),
                };
                let entry = BodyEntry::new(format!("- **{label}**{place}: {title}"), &f.body);
                if blocks {
                    unplaced.push(entry);
                } else {
                    advisories.push(entry);
                }
            }
        }
    }
    PlacedFindings {
        comments,
        unplaced,
        advisories,
    }
}

/// Opens a finding's inline comment, where the PR does not show it and no clipping can reach it, so
/// that its thread can be found without a visible ID.
pub(crate) fn finding_marker(id: &str) -> String {
    format!("<!-- pair-finding:{id} -->")
}

pub(super) fn ensure_pr_matches(
    pr: &PrComparisonSnapshot,
    expected_head: &str,
    expected_base_ref: &str,
) -> Result<(), JobFailure> {
    if !pr.head_sha.eq_ignore_ascii_case(expected_head) {
        return Err(JobFailure::stale(format!(
            "PR #{} head moved from {expected_head} to {}",
            pr.pr_number, pr.head_sha
        )));
    }
    if pr.base_ref_name != expected_base_ref {
        return Err(JobFailure::stale(format!(
            "PR #{} base ref changed from {expected_base_ref} to {}",
            pr.pr_number, pr.base_ref_name
        )));
    }
    Ok(())
}

pub(super) fn format_stale_reason(pr: u64, reason: &StaleReason) -> String {
    match reason {
        StaleReason::HeadMoved { expected, actual } => {
            format!("PR #{pr} head moved from {expected} to {actual}")
        }
        StaleReason::BaseRefChanged { expected, actual } => {
            format!("PR #{pr} base ref changed from {expected} to {actual}")
        }
        StaleReason::MergeBaseChanged { expected, actual } => {
            format!("PR #{pr} merge-base changed from {expected} to {actual:?}")
        }
        StaleReason::ConflictingMerge { conflicting_files } => {
            format!(
                "PR #{pr} conflicts with base: {}",
                conflicting_files.join(", ")
            )
        }
    }
}

#[cfg(test)]
#[path = "github_ops_tests.rs"]
mod tests;
