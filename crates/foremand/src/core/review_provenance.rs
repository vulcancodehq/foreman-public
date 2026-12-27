use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Duration;

use foreman_ipc::peer::resolve_sidecar_expected_peer_uid;
use foreman_ipc::{UnixRpcPool, UnixRpcPoolConfig};
use foreman_protocol::SocketEndpoint;
use foreman_protocol::observability::{ListJobsParams, ListJobsResult};
use foreman_runtime::BoxFuture;
use tokio::sync::OnceCell;

use crate::error::{ForemandError, ForemandResult};

const REVIEWER_PROVENANCE_RPC_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_PROVENANCE_PAGES: usize = 10;
const PROVENANCE_PAGE_LIMIT: u32 = 100;

/// Queries local `foreman-reviewerd` for capability-authenticated lane ownership of `(repo, pr, head_sha)`.
pub trait ReviewerProvenance: Send + Sync {
    /// Returns capability-authenticated `origin_attempt_id`s from local `foreman-reviewerd` jobs
    /// for `(repo, pr, head_sha)`, ignoring founder correlation hints (`corr_attempt_id`).
    fn origin_attempt_ids<'a>(
        &'a self,
        repo: &'a str,
        pr: u64,
        head_sha: &'a str,
    ) -> BoxFuture<'a, ForemandResult<BTreeSet<String>>>;
}

pub(crate) struct UnixSidecarReviewerProvenance {
    path: PathBuf,
    pool: OnceCell<UnixRpcPool>,
}

impl UnixSidecarReviewerProvenance {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self {
            path,
            pool: OnceCell::new(),
        }
    }

    async fn pool(&self) -> ForemandResult<&UnixRpcPool> {
        self.pool
            .get_or_try_init(|| async {
                let uid =
                    resolve_sidecar_expected_peer_uid(&self.path, SocketEndpoint::Reviewer, None)
                        .map_err(|error| ForemandError::Plan(error.to_string()))?;
                Ok(UnixRpcPool::new(
                    self.path.clone(),
                    UnixRpcPoolConfig {
                        max_idle: 2,
                        timeout: REVIEWER_PROVENANCE_RPC_TIMEOUT,
                        expected_peer_uid: Some(uid),
                        ..UnixRpcPoolConfig::default()
                    },
                ))
            })
            .await
    }
}

impl ReviewerProvenance for UnixSidecarReviewerProvenance {
    fn origin_attempt_ids<'a>(
        &'a self,
        repo: &'a str,
        pr: u64,
        head_sha: &'a str,
    ) -> BoxFuture<'a, ForemandResult<BTreeSet<String>>> {
        Box::pin(async move {
            if pr == 0 || head_sha.trim().is_empty() {
                return Ok(BTreeSet::new());
            }
            let pool = self.pool().await?;
            let mut attempts = BTreeSet::new();
            let mut cursor = None;
            let mut seen_cursors = BTreeSet::new();
            for _ in 0..MAX_PROVENANCE_PAGES {
                let params = ListJobsParams {
                    repo: Some(repo.to_owned()),
                    pr: Some(pr),
                    limit: Some(PROVENANCE_PAGE_LIMIT),
                    cursor,
                    ..ListJobsParams::default()
                };
                let page: ListJobsResult = pool
                    .call_typed_idempotent("reviewer.list_jobs", serde_json::to_value(params)?)
                    .await
                    .map_err(|error| ForemandError::Plan(error.to_string()))?;
                for job in page.jobs {
                    if job.repo.eq_ignore_ascii_case(repo)
                        && job.pr == pr
                        && job.head_sha.eq_ignore_ascii_case(head_sha)
                        && let Some(origin) = job.origin_attempt_id
                    {
                        attempts.insert(origin);
                    }
                }
                match page.next_cursor {
                    Some(next) if seen_cursors.insert(next.clone()) => cursor = Some(next),
                    Some(_) => {
                        return Err(ForemandError::Plan(format!(
                            "reviewer.list_jobs repeated pagination cursor for {repo}#{pr}"
                        )));
                    }
                    None => return Ok(attempts),
                }
            }
            Err(ForemandError::Plan(format!(
                "reviewer.list_jobs pagination exceeded {MAX_PROVENANCE_PAGES} pages for {repo}#{pr}"
            )))
        })
    }
}
