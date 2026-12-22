use std::path::PathBuf;
use std::time::Duration;

use foreman_contract::evidence::EvidenceRepeat;
use foreman_ipc::peer::resolve_sidecar_expected_peer_uid;
use foreman_ipc::{UnixRpcPool, UnixRpcPoolConfig};
use foreman_protocol::SocketEndpoint;
use foreman_runtime::BoxFuture;
use serde::{Deserialize, Serialize};
use tokio::sync::OnceCell;

use crate::error::{ForemandError, ForemandResult};

const MERGE_PLAN_RPC_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Serialize)]
pub struct MergePlanRequest {
    pub repo: String,
    pub pr: u64,
    pub head_sha: String,
    pub base_sha: String,
    pub base_ref_name: String,
    pub default_branch: String,
    pub declaration_identity: String,
    pub issues: Vec<MergePlanIssue>,
    pub evidence_repeat: EvidenceRepeat,
}

#[derive(Debug, Serialize)]
pub struct MergePlanIssue {
    pub number: u64,
    pub block_digest: Option<String>,
    pub has_bullet: bool,
    pub block_unreadable: bool,
}

#[derive(Debug, Deserialize)]
pub struct MergePlanDecision {
    pub repo: String,
    pub pr: u64,
    pub head_sha: String,
    pub arm: bool,
    pub reasons: Vec<String>,
}

impl MergePlanDecision {
    pub(super) fn authorizes(&self, repo: &str, pr: u64, head_sha: &str) -> bool {
        self.arm
            && self.repo.eq_ignore_ascii_case(repo)
            && self.pr == pr
            && self.head_sha.eq_ignore_ascii_case(head_sha)
    }
}

pub trait MergePlanEvaluator: Send + Sync {
    fn evaluate(
        &self,
        request: MergePlanRequest,
    ) -> BoxFuture<'_, ForemandResult<MergePlanDecision>>;
}

pub(super) struct UnixSidecarMergePlanner {
    path: PathBuf,
    pool: OnceCell<UnixRpcPool>,
}

impl UnixSidecarMergePlanner {
    pub(super) fn new(path: PathBuf) -> Self {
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
                        timeout: MERGE_PLAN_RPC_TIMEOUT,
                        expected_peer_uid: Some(uid),
                        ..UnixRpcPoolConfig::default()
                    },
                ))
            })
            .await
    }
}

impl MergePlanEvaluator for UnixSidecarMergePlanner {
    fn evaluate(
        &self,
        request: MergePlanRequest,
    ) -> BoxFuture<'_, ForemandResult<MergePlanDecision>> {
        Box::pin(async move {
            let response = self
                .pool()
                .await?
                .call("reviewer.merge_plan", serde_json::to_value(request)?)
                .await
                .map_err(|error| ForemandError::Plan(error.to_string()))?;
            Ok(serde_json::from_value(response)?)
        })
    }
}
