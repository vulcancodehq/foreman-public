mod merge_state;
mod pagination;
mod relations;
mod wire;
mod workflows;

use std::collections::HashMap;
use std::sync::Arc;

use base64::Engine as _;
use chrono::DateTime;
use foreman_contract::health::WorkflowFile;
use foreman_contract::snapshot::{MainCommit, SnapshotCheck};
use foreman_git::RepoSlug;
use foreman_github::{GitHubClient, GitHubError, Priority, RateLimitGovernor, RequestOptions};
use foreman_runtime::BoxFuture;
use secrecy::SecretString;
use serde::de::DeserializeOwned;
use tracing::debug;
use url::form_urlencoded;

use crate::ControlPlaneTokenProvider;
use crate::error::{ForemandError, ForemandResult};
use crate::sidecar::MAX_MAIN_HEALTH_COMMITS;
use crate::snapshot_builder::PAIR_REVIEW_CHECK;

use self::pagination::DeltaPages;
use self::wire::*;
use super::delta::{
    DeltaCheckRun, DeltaFetchOutcome, DeltaIssue, DeltaPull, DeltaPullMergeState, DeltaReview,
    HydratedRelations, RepoConfigRead, TrackerDeltaClient,
};
use super::{sync_sha, validate_sync_ref};

pub const DEFAULT_SYNC_PAGE_SIZE: usize = 100;
const MAX_SYNC_PAGES: usize = 200;
const MAX_REPO_CONFIG_BYTES: usize = 256 * 1024;
const MAX_PR_FILES: usize = 3_000;

/// Percent-encodes each `/`-separated ref segment while rejecting `.` and `..` segments.
fn encode_ref_segments(git_ref: &str) -> ForemandResult<String> {
    validate_sync_ref(git_ref)?;
    let mut encoded = Vec::new();
    for seg in git_ref.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(ForemandError::InvalidParams(
                "invalid default branch ref segment".into(),
            ));
        }
        encoded.push(foreman_protocol::percent_encode_rfc3986(seg));
    }
    Ok(encoded.join("/"))
}

fn build_query_path(base: &str, pairs: &[(&str, &str)]) -> String {
    let mut ser = form_urlencoded::Serializer::new(String::new());
    for &(k, v) in pairs {
        ser.append_pair(k, v);
    }
    format!("{base}?{}", ser.finish())
}

/// Production [`TrackerDeltaClient`] backed by [`foreman_github::GitHubClient`]. Reads at
/// background priority unless it came from [`TrackerDeltaClient::foreground`].
#[derive(Clone)]
pub struct GitHubDeltaClient {
    client: Arc<GitHubClient>,
    tokens: Arc<ControlPlaneTokenProvider>,
    page_size: usize,
    priority: Priority,
}

impl GitHubDeltaClient {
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
        Self {
            client,
            tokens,
            page_size: DEFAULT_SYNC_PAGE_SIZE,
            priority: Priority::Background,
        }
    }

    pub fn with_page_size(mut self, page_size: usize) -> Self {
        self.page_size = page_size.clamp(1, DEFAULT_SYNC_PAGE_SIZE);
        self
    }

    fn options(&self) -> RequestOptions {
        RequestOptions::with_priority(self.priority)
    }

    async fn get<W: DeserializeOwned>(&self, slug: &RepoSlug, path: &str) -> ForemandResult<W> {
        self.tokens
            .request(slug, &self.client, |token| async move {
                self.client.get(&token, path, self.options()).await
            })
            .await
    }

    async fn read_commit_checks(
        &self,
        slug: &RepoSlug,
        head_sha: &str,
    ) -> ForemandResult<Vec<CommitCheck>> {
        let sha = sync_sha(head_sha, "check target")?;
        let (o, n, ps_str) = (slug.owner(), slug.name(), self.page_size.to_string());
        let base = format!("/repos/{o}/{n}/commits/{sha}/check-runs");
        let mut checks = Vec::new();
        let mut page = 1usize;
        while page <= MAX_SYNC_PAGES {
            let p = page.to_string();
            let path = build_query_path(&base, &[("per_page", &ps_str), ("page", &p)]);
            let env: WireCheckRuns = self.get(slug, &path).await?;
            let count = env.check_runs.len();
            checks.extend(
                env.check_runs
                    .into_iter()
                    .map(|run| wire_check_to_commit_check(slug.as_str(), run)),
            );
            if count < self.page_size {
                break;
            }
            page += 1;
        }
        retain_latest_ordinary_check_runs(&mut checks);

        let statuses = self.read_commit_statuses(slug, &sha).await?.into_iter();
        checks.extend(statuses.map(|check| CommitCheck {
            check,
            app_id: None,
        }));
        Ok(checks)
    }

    async fn read_commit_statuses(
        &self,
        slug: &RepoSlug,
        sha: &str,
    ) -> ForemandResult<Vec<SnapshotCheck>> {
        let path = format!(
            "/repos/{}/{}/commits/{sha}/status",
            slug.owner(),
            slug.name()
        );
        match self.get::<WireCombinedStatus>(slug, &path).await {
            Ok(combined) => {
                let statuses = combined.statuses.into_iter();
                Ok(statuses
                    .map(|status| wire_status_to_snapshot(slug.as_str(), status))
                    .collect())
            }
            Err(ForemandError::GitHub(err)) if err.status_code() == Some(404) => {
                debug!(repo = %slug.as_str(), sha = %sha, error = %err, "commit has no readable statuses");
                Ok(Vec::new())
            }
            Err(err) => Err(err),
        }
    }
}

impl TrackerDeltaClient for GitHubDeltaClient {
    fn rate_limit_governor(&self) -> Option<&RateLimitGovernor> {
        Some(self.client.governor())
    }

    fn foreground(&self) -> Option<Arc<dyn TrackerDeltaClient>> {
        Some(Arc::new(Self {
            priority: Priority::Normal,
            ..self.clone()
        }))
    }

    fn fetch_issues_delta<'a>(
        &'a self,
        slug: &'a RepoSlug,
        watermark_unix: Option<i64>,
        etag: Option<&'a str>,
    ) -> BoxFuture<'a, ForemandResult<DeltaFetchOutcome<Vec<DeltaIssue>>>> {
        Box::pin(async move {
            let base = format!("/repos/{}/{}/issues", slug.owner(), slug.name());
            let ps = self.page_size.to_string();
            self.fetch_etag_paginated(
                slug,
                etag,
                watermark_unix,
                DeltaPages {
                    path: |page: usize| {
                        let p = page.to_string();
                        build_query_path(
                            &base,
                            &[
                                ("state", "all"),
                                ("sort", "updated"),
                                ("direction", "desc"),
                                ("per_page", &ps),
                                ("page", &p),
                            ],
                        )
                    },
                    convert: convert_wire_issues,
                    updated_at: |i| i.updated_at,
                },
            )
            .await
        })
    }

    fn fetch_pulls_delta<'a>(
        &'a self,
        slug: &'a RepoSlug,
        state: &'a str,
        watermark_unix: Option<i64>,
        etag: Option<&'a str>,
    ) -> BoxFuture<'a, ForemandResult<DeltaFetchOutcome<Vec<DeltaPull>>>> {
        Box::pin(async move {
            let base = format!("/repos/{}/{}/pulls", slug.owner(), slug.name());
            let ps = self.page_size.to_string();
            let eff_state = if state.eq_ignore_ascii_case("open") {
                "open"
            } else {
                "all"
            };
            self.fetch_etag_paginated(
                slug,
                etag,
                watermark_unix,
                DeltaPages {
                    path: |page: usize| {
                        let p = page.to_string();
                        build_query_path(
                            &base,
                            &[
                                ("state", eff_state),
                                ("sort", "updated"),
                                ("direction", "desc"),
                                ("per_page", &ps),
                                ("page", &p),
                            ],
                        )
                    },
                    convert: convert_wire_pulls,
                    updated_at: |pr| pr.updated_at,
                },
            )
            .await
        })
    }

    fn fetch_default_branch_sha<'a>(
        &'a self,
        slug: &'a RepoSlug,
        default_branch: &'a str,
    ) -> BoxFuture<'a, ForemandResult<Option<String>>> {
        Box::pin(async move {
            let encoded_branch = encode_ref_segments(default_branch)?;
            let path = format!(
                "/repos/{}/{}/git/ref/heads/{encoded_branch}",
                slug.owner(),
                slug.name()
            );
            let r: WireGitRef = self.get(slug, &path).await?;
            Ok(Some(sync_sha(&r.object.sha, "default branch ref")?))
        })
    }

    fn fetch_pull_merge_states<'a>(
        &'a self,
        slug: &'a RepoSlug,
    ) -> BoxFuture<'a, ForemandResult<Vec<DeltaPullMergeState>>> {
        Box::pin(self.read_pull_merge_states(slug))
    }

    fn fetch_issue_relations<'a>(
        &'a self,
        slug: &'a RepoSlug,
        issues: &'a [u64],
    ) -> BoxFuture<'a, ForemandResult<HydratedRelations>> {
        Box::pin(self.hydrate_relations(slug, issues))
    }

    fn fetch_pull_files<'a>(
        &'a self,
        slug: &'a RepoSlug,
        pr_number: u64,
    ) -> BoxFuture<'a, ForemandResult<Option<Vec<String>>>> {
        Box::pin(async move {
            let base = format!(
                "/repos/{}/{}/pulls/{pr_number}/files",
                slug.owner(),
                slug.name()
            );
            let ps = self.page_size.to_string();
            let (items, truncated) = self
                .fetch_paginated::<WireFilename>(slug, |page| {
                    let p = page.to_string();
                    build_query_path(&base, &[("per_page", &ps), ("page", &p)])
                })
                .await?;
            if truncated || items.len() >= MAX_PR_FILES {
                return Ok(None);
            }
            if items.iter().any(WireFilename::incomplete) {
                return Err(ForemandError::InvalidParams(format!(
                    "GitHub returned an incomplete file entry for PR #{pr_number}"
                )));
            }
            let mut files: Vec<String> = items
                .into_iter()
                .flat_map(|file| std::iter::once(file.filename).chain(file.previous_filename))
                .collect();
            files.sort();
            files.dedup();
            Ok(Some(files))
        })
    }

    fn fetch_default_branch_commits<'a>(
        &'a self,
        slug: &'a RepoSlug,
        default_branch: &'a str,
        limit: usize,
    ) -> BoxFuture<'a, ForemandResult<Option<Vec<MainCommit>>>> {
        Box::pin(async move {
            validate_sync_ref(default_branch)?;
            let capped = limit.clamp(1, MAX_MAIN_HEALTH_COMMITS).to_string();
            let base = format!("/repos/{}/{}/commits", slug.owner(), slug.name());
            let path = build_query_path(&base, &[("sha", default_branch), ("per_page", &capped)]);
            let raw: Vec<WireSha> = self.get(slug, &path).await?;
            let mut out = Vec::with_capacity(raw.len());
            for item in raw {
                let sha = sync_sha(&item.sha, "default branch commit")?;
                let checks = self.read_commit_checks(slug, &sha).await?;
                let checks = checks.into_iter().map(|entry| entry.check).collect();
                out.push(MainCommit { oid: sha, checks });
            }
            Ok(Some(out))
        })
    }

    fn fetch_workflow_files<'a>(
        &'a self,
        slug: &'a RepoSlug,
        commit: &'a str,
    ) -> BoxFuture<'a, ForemandResult<Option<Vec<WorkflowFile>>>> {
        Box::pin(async move { self.read_workflow_files(slug, commit).await.map(Some) })
    }

    fn fetch_pull_checks<'a>(
        &'a self,
        slug: &'a RepoSlug,
        head_sha: &'a str,
    ) -> BoxFuture<'a, ForemandResult<Option<Vec<DeltaCheckRun>>>> {
        Box::pin(async move {
            let checks = self.read_commit_checks(slug, head_sha).await?;
            Ok(Some(checks.into_iter().map(Into::into).collect()))
        })
    }

    fn fetch_pull_reviews<'a>(
        &'a self,
        slug: &'a RepoSlug,
        pr_number: u64,
    ) -> BoxFuture<'a, ForemandResult<Option<Vec<DeltaReview>>>> {
        Box::pin(async move {
            let base = format!(
                "/repos/{}/{}/pulls/{pr_number}/reviews",
                slug.owner(),
                slug.name()
            );
            let ps = self.page_size.to_string();
            let (batch, _truncated) = self
                .fetch_paginated::<WireReview>(slug, |page| {
                    let p = page.to_string();
                    build_query_path(&base, &[("per_page", &ps), ("page", &p)])
                })
                .await?;
            Ok(Some(
                batch
                    .into_iter()
                    .map(|r| DeltaReview {
                        id: r.id,
                        author: r.user.map(|u| u.login),
                        state: r.state.to_ascii_lowercase(),
                        submitted_at: r
                            .submitted_at
                            .as_deref()
                            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                            .map(|dt| dt.timestamp()),
                        commit_id: r.commit_id,
                        body: r.body,
                    })
                    .collect(),
            ))
        })
    }

    fn fetch_repo_config<'a>(
        &'a self,
        slug: &'a RepoSlug,
        default_branch: &'a str,
        current_config_sha: Option<&'a str>,
    ) -> BoxFuture<'a, ForemandResult<RepoConfigRead>> {
        Box::pin(async move {
            validate_sync_ref(default_branch)?;
            let base = format!(
                "/repos/{}/{}/contents/.github/foreman.yml",
                slug.owner(),
                slug.name()
            );
            let path = build_query_path(&base, &[("ref", default_branch)]);
            let file: WireFileContent = match self.get(slug, &path).await {
                Ok(v) => v,
                Err(ForemandError::GitHub(
                    GitHubError::NotFound { .. } | GitHubError::Api { status: 404, .. },
                )) => {
                    return Ok(RepoConfigRead::Deleted);
                }
                Err(err) => return Err(err),
            };
            let sha = sync_sha(&file.sha, "repository config")?;
            if current_config_sha.is_some_and(|cur| cur.eq_ignore_ascii_case(&sha)) {
                return Ok(RepoConfigRead::Unchanged);
            }
            if file
                .size
                .is_some_and(|sz| sz as usize > MAX_REPO_CONFIG_BYTES)
            {
                return Err(ForemandError::InvalidParams(format!(
                    ".github/foreman.yml exceeds {} byte cap",
                    MAX_REPO_CONFIG_BYTES
                )));
            }
            match file.encoding.as_deref() {
                None | Some("base64") | Some("BASE64") => {}
                Some(_) => {
                    return Err(ForemandError::InvalidParams(
                        "unsupported .github/foreman.yml encoding".into(),
                    ));
                }
            }
            let raw = file.content.ok_or_else(|| {
                ForemandError::InvalidParams(".github/foreman.yml has no content".into())
            })?;
            let compact: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
            if compact.len() > MAX_REPO_CONFIG_BYTES * 2 {
                return Err(ForemandError::InvalidParams(
                    ".github/foreman.yml payload exceeds size cap".to_owned(),
                ));
            }
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(compact)
                .map_err(|_| ForemandError::InvalidParams("bad config base64".into()))?;
            if bytes.len() > MAX_REPO_CONFIG_BYTES {
                return Err(ForemandError::InvalidParams(
                    ".github/foreman.yml decoded size exceeds cap".to_owned(),
                ));
            }
            let yaml = String::from_utf8(bytes)
                .map_err(|_| ForemandError::InvalidParams("non-UTF-8 config".into()))?;
            Ok(RepoConfigRead::Updated { yaml, sha })
        })
    }
}

/// Drops strictly lower check-run IDs among fully identified ordinary check runs sharing
/// `(name, issuer, app_id)`. Independent monitored gates on one commit are assumed to have
/// distinct names; highest-ID ties, ambiguous rows, commit statuses, and `Pair review` are kept.
fn retain_latest_ordinary_check_runs(checks: &mut Vec<CommitCheck>) {
    let mut latest: HashMap<(&str, &str, u64), u64> = HashMap::new();
    for entry in checks.iter() {
        if let Some((key, id)) = ordinary_check_run_key(entry) {
            latest
                .entry(key)
                .and_modify(|max| *max = (*max).max(id))
                .or_insert(id);
        }
    }
    let keep: Vec<bool> = checks
        .iter()
        .map(|entry| {
            ordinary_check_run_key(entry)
                .is_none_or(|(key, id)| latest.get(&key).is_none_or(|&max| id >= max))
        })
        .collect();
    let mut flags = keep.into_iter();
    checks.retain(|_| flags.next().unwrap_or(true));
}

fn ordinary_check_run_key(entry: &CommitCheck) -> Option<((&str, &str, u64), u64)> {
    if entry.check.name == PAIR_REVIEW_CHECK {
        return None;
    }
    Some((
        (
            entry.check.name.as_str(),
            entry.check.issuer.as_deref()?,
            entry.app_id?,
        ),
        entry.check.job?,
    ))
}
