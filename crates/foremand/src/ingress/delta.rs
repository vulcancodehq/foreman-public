use std::collections::HashSet;
use std::sync::Arc;

use foreman_contract::health::WorkflowFile;
use foreman_contract::snapshot::{MainCommit, SnapshotCheck};
use foreman_git::RepoSlug;
use foreman_github::RateLimitGovernor;
use foreman_protocol::IssueRelationKind;
use foreman_runtime::BoxFuture;
use foreman_store::IssueRelation;
use serde::{Deserialize, Serialize};

use crate::error::ForemandResult;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeltaFetchOutcome<T> {
    NotModified,
    Modified { items: T, etag: Option<String> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeltaIssue {
    pub number: u64,
    pub state: String,
    pub title: String,
    pub body: String,
    pub labels: Vec<String>,
    pub milestone: Option<String>,
    pub issue_type: Option<String>,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeltaPull {
    pub number: u64,
    pub head_sha: String,
    pub base_sha: String,
    pub base_ref: String,
    pub branch: String,
    pub state: String,
    pub draft: bool,
    pub auto_merge: bool,
    pub body: Option<String>,
    pub closing_issues: Vec<u64>,
    pub merge_sha: Option<String>,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeltaPullMergeState {
    pub number: u64,
    pub head_sha: String,
    pub base_sha: String,
    pub status: String,
}

/// The default is an answer in which nothing was fetched in full.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HydratedRelations {
    pub relations: Vec<IssueRelation>,
    fetched: FetchedRelations,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FetchedRelations {
    Requested,
    Only(HashSet<(u64, IssueRelationKind)>),
}

impl Default for FetchedRelations {
    fn default() -> Self {
        Self::Only(HashSet::new())
    }
}

impl HydratedRelations {
    /// Both kinds of relations of every requested issue.
    pub fn complete(relations: Vec<IssueRelation>) -> Self {
        Self {
            relations,
            fetched: FetchedRelations::Requested,
        }
    }

    /// Relations of which only the issues and kinds in `fetched` were returned in full.
    pub fn partial(
        relations: Vec<IssueRelation>,
        fetched: HashSet<(u64, IssueRelationKind)>,
    ) -> Self {
        Self {
            relations,
            fetched: FetchedRelations::Only(fetched),
        }
    }

    pub(super) fn into_fetched(
        self,
        requested: &[u64],
    ) -> (HashSet<(u64, IssueRelationKind)>, Vec<IssueRelation>) {
        let fetched = match self.fetched {
            FetchedRelations::Only(fetched) => fetched,
            FetchedRelations::Requested => requested
                .iter()
                .flat_map(|&issue| IssueRelation::KINDS.map(|kind| (issue, kind)))
                .collect(),
        };
        (fetched, self.relations)
    }
}

/// GitHub's answer about `.github/foreman.yml`, compared with the blob already stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepoConfigRead {
    Updated {
        yaml: String,
        sha: String,
    },
    Unchanged,
    /// GitHub found no file. It answers the same when the branch or repository is missing, so
    /// confirm that the branch exists before discarding a stored configuration.
    Deleted,
}

pub use crate::snapshot_builder::StoredReview as DeltaReview;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeltaCheckRun {
    pub name: String,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issuer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
}

impl From<SnapshotCheck> for DeltaCheckRun {
    fn from(check: SnapshotCheck) -> Self {
        Self {
            name: check.name,
            state: check.state,
            issuer: check.issuer,
            id: check.job,
        }
    }
}

/// Injectable client trait for paginated conditional `ETag` delta catch-up syncs.
pub trait TrackerDeltaClient: Send + Sync {
    fn rate_limit_governor(&self) -> Option<&RateLimitGovernor> {
        None
    }

    /// This client reading at foreground priority, or `None` if it has no priorities.
    fn foreground(&self) -> Option<Arc<dyn TrackerDeltaClient>> {
        None
    }

    fn fetch_issues_delta<'a>(
        &'a self,
        slug: &'a RepoSlug,
        watermark_unix: Option<i64>,
        etag: Option<&'a str>,
    ) -> BoxFuture<'a, ForemandResult<DeltaFetchOutcome<Vec<DeltaIssue>>>>;

    fn fetch_pulls_delta<'a>(
        &'a self,
        slug: &'a RepoSlug,
        state: &'a str,
        watermark_unix: Option<i64>,
        etag: Option<&'a str>,
    ) -> BoxFuture<'a, ForemandResult<DeltaFetchOutcome<Vec<DeltaPull>>>>;

    fn fetch_pull_merge_states<'a>(
        &'a self,
        _slug: &'a RepoSlug,
    ) -> BoxFuture<'a, ForemandResult<Vec<DeltaPullMergeState>>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn fetch_default_branch_sha<'a>(
        &'a self,
        slug: &'a RepoSlug,
        default_branch: &'a str,
    ) -> BoxFuture<'a, ForemandResult<Option<String>>>;

    fn fetch_issue_relations<'a>(
        &'a self,
        slug: &'a RepoSlug,
        issues: &'a [u64],
    ) -> BoxFuture<'a, ForemandResult<HydratedRelations>>;

    fn fetch_pull_files<'a>(
        &'a self,
        _slug: &'a RepoSlug,
        _pr_number: u64,
    ) -> BoxFuture<'a, ForemandResult<Option<Vec<String>>>> {
        Box::pin(async { Ok(None) })
    }

    fn fetch_default_branch_commits<'a>(
        &'a self,
        _slug: &'a RepoSlug,
        _default_branch: &'a str,
        _limit: usize,
    ) -> BoxFuture<'a, ForemandResult<Option<Vec<MainCommit>>>> {
        Box::pin(async { Ok(None) })
    }

    /// Reads the workflows at `commit`, or returns `None` if this client cannot read them.
    fn fetch_workflow_files<'a>(
        &'a self,
        _slug: &'a RepoSlug,
        _commit: &'a str,
    ) -> BoxFuture<'a, ForemandResult<Option<Vec<WorkflowFile>>>> {
        Box::pin(async { Ok(None) })
    }

    fn fetch_pull_checks<'a>(
        &'a self,
        _slug: &'a RepoSlug,
        _head_sha: &'a str,
    ) -> BoxFuture<'a, ForemandResult<Option<Vec<DeltaCheckRun>>>> {
        Box::pin(async { Ok(None) })
    }

    fn fetch_pull_reviews<'a>(
        &'a self,
        _slug: &'a RepoSlug,
        _pr_number: u64,
    ) -> BoxFuture<'a, ForemandResult<Option<Vec<DeltaReview>>>> {
        Box::pin(async { Ok(None) })
    }

    fn fetch_repo_config<'a>(
        &'a self,
        _slug: &'a RepoSlug,
        _default_branch: &'a str,
        _current_config_sha: Option<&'a str>,
    ) -> BoxFuture<'a, ForemandResult<RepoConfigRead>> {
        Box::pin(async { Ok(RepoConfigRead::Unchanged) })
    }
}
