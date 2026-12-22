use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use foreman_contract::config::{PrCheckPolicy, parse_config};
use foreman_protocol::{is_zero_sha, validate_commit_sha};
use foreman_store::{PullRecord, RepoRecord};
use serde_json::{Value, json};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::core::DaemonCore;
use crate::error::ForemandResult;
use crate::github_gateway::GitHubGateway;

use super::PullKey;

const MAX_PROOFS: usize = 256;
const PULL_QUERY: &str = "query ConfiguredPrCheckPull($owner: String!, $repo: String!, $pr: Int!) { repository(owner: $owner, name: $repo) { defaultBranchRef { name target { oid } } pullRequest(number: $pr) { state headRefOid baseRefName headRepository { nameWithOwner } } } }";

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Revision {
    pub(super) head: String,
    base: String,
    pub(super) default_branch: String,
    default_head: Option<String>,
    config_sha: Option<String>,
}

impl Revision {
    pub(super) fn open(repo: &RepoRecord, pull: &PullRecord) -> Option<Self> {
        if !pull.state.eq_ignore_ascii_case("open") {
            return None;
        }
        Some(Self {
            head: validate_commit_sha(&pull.head_sha).filter(|sha| !is_zero_sha(sha))?,
            base: pull.base_sha.clone(),
            default_branch: repo.default_branch.clone(),
            default_head: repo.default_sha.clone(),
            config_sha: repo.config_sha.clone(),
        })
    }
}

pub(super) struct PinnedPolicy {
    pub(super) config_commit: String,
    pub(super) policy: PrCheckPolicy,
    _slot: OwnedSemaphorePermit,
}

#[derive(Clone)]
pub(super) enum Proof {
    Eligible(Arc<PinnedPolicy>),
    Ineligible,
    Deferred,
}

struct CachedProof {
    key: PullKey,
    revision: Revision,
    proof: Proof,
}

pub(super) struct Policies {
    entries: Mutex<VecDeque<CachedProof>>,
    slots: Arc<Semaphore>,
}

impl Default for Policies {
    fn default() -> Self {
        Self {
            entries: Mutex::default(),
            slots: Arc::new(Semaphore::new(MAX_PROOFS)),
        }
    }
}

impl Policies {
    pub(super) fn invalidate(&self, key: &PullKey, revision: Option<&Revision>) {
        self.entries
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .retain(|entry| &entry.key != key || revision == Some(&entry.revision));
    }

    pub(super) async fn resolve(
        &self,
        core: &DaemonCore,
        key: &PullKey,
        revision: &Revision,
    ) -> ForemandResult<Proof> {
        if let Some(proof) = self.cached(key, revision) {
            return Ok(proof);
        }
        let Ok(slot) = self.slots.clone().try_acquire_owned() else {
            return Ok(Proof::Deferred);
        };
        let Some(proof) = prove(core, key, revision, slot).await? else {
            return Ok(Proof::Deferred);
        };
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if entries.len() == MAX_PROOFS {
            let Some(index) = entries
                .iter()
                .position(|entry| matches!(entry.proof, Proof::Ineligible))
            else {
                return Ok(proof);
            };
            entries.remove(index);
        }
        entries.push_back(CachedProof {
            key: key.clone(),
            revision: revision.clone(),
            proof: proof.clone(),
        });
        Ok(proof)
    }

    fn cached(&self, key: &PullKey, revision: &Revision) -> Option<Proof> {
        self.entries
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .find(|entry| &entry.key == key && &entry.revision == revision)
            .map(|entry| entry.proof.clone())
    }
}

pub(super) fn configured_policy(yaml: Option<&str>) -> Option<PrCheckPolicy> {
    parse_config(yaml?).ok()?.pr_check
}

async fn prove(
    core: &DaemonCore,
    key: &PullKey,
    revision: &Revision,
    slot: OwnedSemaphorePermit,
) -> ForemandResult<Option<Proof>> {
    let github = GitHubGateway::for_repo(core, &key.repo)?;
    let data = github.repo_query(PULL_QUERY, json!({"pr": key.pr})).await?;
    let repo = &data["repository"];
    if !open_head(repo, &revision.head, &revision.default_branch) {
        return Ok(None);
    }
    if !eligible_target(repo, &key.repo, &revision.default_branch) {
        return Ok(Some(Proof::Ineligible));
    }
    let Some(config_commit) = repo
        .pointer("/defaultBranchRef/target/oid")
        .and_then(Value::as_str)
        .and_then(validate_commit_sha)
        .filter(|sha| !is_zero_sha(sha))
    else {
        return Ok(None);
    };
    let config = github
        .file_at_ref(&config_commit, ".github/foreman.yml")
        .await?;
    let proof = match configured_policy(config.as_deref()) {
        Some(policy) => Proof::Eligible(Arc::new(PinnedPolicy {
            config_commit,
            policy,
            _slot: slot,
        })),
        None => Proof::Ineligible,
    };
    Ok(Some(proof))
}

pub(super) async fn revalidate(
    github: &GitHubGateway<'_>,
    key: &PullKey,
    head: &str,
    branch: &str,
) -> ForemandResult<bool> {
    let data = github.repo_query(PULL_QUERY, json!({"pr": key.pr})).await?;
    let repo = &data["repository"];
    Ok(open_head(repo, head, branch) && eligible_target(repo, &key.repo, branch))
}

fn open_head(repo: &Value, head: &str, branch: &str) -> bool {
    let pull = &repo["pullRequest"];
    repo["defaultBranchRef"]["name"] == branch
        && pull["state"] == "OPEN"
        && pull["headRefOid"]
            .as_str()
            .is_some_and(|sha| sha.eq_ignore_ascii_case(head))
}

fn eligible_target(repo: &Value, slug: &str, branch: &str) -> bool {
    let pull = &repo["pullRequest"];
    pull["baseRefName"] == branch
        && pull
            .pointer("/headRepository/nameWithOwner")
            .and_then(Value::as_str)
            .is_some_and(|name| name.eq_ignore_ascii_case(slug))
}
