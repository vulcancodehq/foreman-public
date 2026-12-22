mod plan;

pub use plan::{
    EvidenceImageInput, EvidenceUploadOutcome, MAX_EVIDENCE_IMAGES_PER_HEAD, PlannedEvidenceImage,
    PublishedEvidenceFile, plan_evidence_images, validate_evidence_repo,
};
use plan::{has_unsafe_url_or_path_chars, validate_plan};
pub(crate) use plan::{plan_owned_evidence_images, validate_evidence_file_path};

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex as StdMutex, OnceLock, Weak};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use foreman_git::{validate_commit_sha, validate_git_ref};
use foreman_github::{GitHubClient, Priority, RequestOptions, SecretString};
use foreman_protocol::encode_path_segments;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::JoinSet;

use crate::error::{QaError, QaResult};
use crate::github_evidence::{
    EvidenceRef, RepoMetaResponse, ShaResp, list_evidence_dirs, verify_evidence_readback,
};

/// Default bounded concurrency for parallel `POST /git/blobs` uploads.
pub const DEFAULT_UPLOAD_CONCURRENCY: usize = 8;

/// Maximum retry attempts for fast-forward `PATCH /git/refs/heads/<default>` races.
pub const MAX_REF_UPDATE_RETRIES: usize = 6;

fn evidence_repo_lock(evidence_repo: &str) -> Arc<AsyncMutex<()>> {
    static LOCKS: OnceLock<StdMutex<HashMap<String, Weak<AsyncMutex<()>>>>> = OnceLock::new();
    let map = LOCKS.get_or_init(|| StdMutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    let key = evidence_repo.to_ascii_lowercase();
    if let Some(existing) = guard.get(&key).and_then(Weak::upgrade) {
        return existing;
    }
    if guard.len() > 64 {
        guard.retain(|_, weak| weak.strong_count() > 0);
    }
    let lock = Arc::new(AsyncMutex::new(()));
    guard.insert(key, Arc::downgrade(&lock));
    lock
}

fn ref_conflict_backoff(attempt: usize, repo: &str, parent_sha: &str) -> Duration {
    let base_ms = 10u64.saturating_mul(1u64 << attempt.min(3));
    let entropy = u64::from(std::process::id()) ^ (uuid::Uuid::new_v4().as_u128() as u64);
    let jitter_seed = repo
        .bytes()
        .chain(parent_sha.bytes())
        .fold(entropy ^ (attempt as u64), |acc, b| {
            acc.wrapping_mul(31).wrapping_add(u64::from(b))
        });
    Duration::from_millis(base_ms + (jitter_seed % 25))
}

fn validate_branch_name(branch: &str, repo: &str) -> QaResult<String> {
    if branch.is_empty() || has_unsafe_url_or_path_chars(branch) {
        return Err(QaError::InvalidEvidenceRepo(format!(
            "evidence repository '{repo}' has unsafe default_branch '{branch}'"
        )));
    }
    validate_git_ref(&format!("refs/heads/{branch}")).map_err(|err| {
        QaError::InvalidEvidenceRepo(format!(
            "evidence repository '{repo}' has invalid default_branch '{branch}': {err}"
        ))
    })?;
    Ok(branch.to_owned())
}

#[derive(Deserialize)]
struct GitRefResponse {
    object: ShaResp,
}

#[derive(Serialize)]
struct CreateBlobBody {
    content: String,
    encoding: &'static str,
}

#[derive(Deserialize)]
struct GitCommitResponse {
    tree: ShaResp,
}

#[derive(Serialize)]
struct CreateTreeBody {
    base_tree: String,
    tree: Vec<TreeEntryBody>,
}

#[derive(Serialize)]
struct TreeEntryBody {
    path: String,
    mode: &'static str,
    #[serde(rename = "type")]
    entry_type: &'static str,
    sha: String,
}

#[derive(Serialize)]
struct CreateCommitBody {
    message: String,
    tree: String,
    parents: Vec<String>,
}

#[derive(Serialize)]
struct UpdateRefBody {
    sha: String,
    force: bool,
}

pub struct PublishEvidenceRequest<'a> {
    pub evidence_repo: &'a str,
    pub product_repo: &'a str,
    pub planned: &'a [PlannedEvidenceImage],
    pub upload_concurrency: usize,
}

/// Creates immutable evidence files and verifies them at the published commit.
pub async fn publish_evidence_images_with(
    client: &Arc<GitHubClient>,
    token: &SecretString,
    request: PublishEvidenceRequest<'_>,
) -> QaResult<EvidenceUploadOutcome> {
    let repo = validate_evidence_repo(request.evidence_repo, request.product_repo)?;
    validate_plan(request.planned)?;
    let writer = EvidenceWriter {
        client,
        token,
        repo: repo.as_str(),
    };
    let default_branch = writer.default_branch().await?;
    let repo_mutex = evidence_repo_lock(writer.repo);
    let _guard = repo_mutex.lock().await;
    writer
        .publish(
            &default_branch,
            request.planned,
            request.upload_concurrency.clamp(1, 16),
        )
        .await
}

struct EvidenceWriter<'a> {
    client: &'a Arc<GitHubClient>,
    token: &'a SecretString,
    repo: &'a str,
}

impl EvidenceWriter<'_> {
    async fn default_branch(&self) -> QaResult<String> {
        let meta: RepoMetaResponse = self
            .client
            .get(
                self.token,
                &format!("/repos/{}", self.repo),
                RequestOptions::with_priority(Priority::Normal),
            )
            .await?;
        if !meta.private {
            return Err(QaError::InvalidEvidenceRepo(format!(
                "evidence repository '{}' must be private",
                self.repo,
            )));
        }
        let branch = meta.default_branch.ok_or_else(|| {
            QaError::InvalidEvidenceRepo(format!(
                "evidence repository '{}' has no default_branch",
                self.repo,
            ))
        })?;
        validate_branch_name(&branch, self.repo)
    }

    async fn publish(
        &self,
        branch: &str,
        planned: &[PlannedEvidenceImage],
        concurrency: usize,
    ) -> QaResult<EvidenceUploadOutcome> {
        let branch = encode_path_segments(branch);
        let ref_path = format!("/repos/{}/git/ref/heads/{branch}", self.repo);
        let patch_path = format!("/repos/{}/git/refs/heads/{branch}", self.repo);
        let files = planned
            .iter()
            .map(PlannedEvidenceImage::to_published)
            .collect::<Vec<_>>();
        let mut uploaded = BTreeSet::new();
        for attempt in 0..MAX_REF_UPDATE_RETRIES {
            let parent: GitRefResponse = self
                .client
                .get(
                    self.token,
                    &ref_path,
                    RequestOptions::with_priority(Priority::Normal),
                )
                .await?;
            let parent = evidence_sha(&parent.object.sha, "branch tip")?;
            let missing = self.missing_files(&parent, planned).await?;
            let reused_blobs = planned.len() - missing.len();
            let commit = if missing.is_empty() {
                parent
            } else {
                let fresh = missing
                    .iter()
                    .copied()
                    .filter(|file| uploaded.insert(file.blob_sha.as_str()))
                    .collect::<Vec<_>>();
                self.upload_blobs(&fresh, concurrency).await?;
                let commit = self.create_commit(&parent, &missing).await?;
                match self
                    .client
                    .patch::<_, serde_json::Value>(
                        self.token,
                        &patch_path,
                        &UpdateRefBody {
                            sha: commit.clone(),
                            force: false,
                        },
                        RequestOptions::with_priority(Priority::Normal),
                    )
                    .await
                {
                    Ok(_) => {
                        verify_evidence_readback(
                            self.client,
                            self.token,
                            self.repo,
                            &commit,
                            &files,
                        )
                        .await?
                    }
                    Err(error) if matches!(error.status_code(), Some(409 | 422)) => {
                        if attempt + 1 == MAX_REF_UPDATE_RETRIES {
                            return Err(QaError::RefConflict(format!(
                                "failed to update {patch_path} after {MAX_REF_UPDATE_RETRIES} attempts: {error}",
                            )));
                        }
                        tokio::time::sleep(ref_conflict_backoff(attempt, self.repo, &parent)).await;
                        continue;
                    }
                    Err(error) => return Err(error.into()),
                }
                commit
            };
            return Ok(EvidenceUploadOutcome {
                repository: self.repo.to_owned(),
                commit,
                files,
                uploaded_blobs: uploaded.len(),
                reused_blobs,
            });
        }
        Err(QaError::RefConflict(format!(
            "exhausted {MAX_REF_UPDATE_RETRIES} ref update attempts on {patch_path}"
        )))
    }

    async fn missing_files<'a>(
        &self,
        commit: &str,
        planned: &'a [PlannedEvidenceImage],
    ) -> QaResult<Vec<&'a PlannedEvidenceImage>> {
        let existing = list_evidence_dirs(
            self.client,
            self.token,
            EvidenceRef {
                repo: self.repo,
                commit,
            },
            &planned
                .iter()
                .map(|file| file.path.as_str())
                .collect::<Vec<_>>(),
            true,
        )
        .await?;
        let mut missing = Vec::new();
        for file in planned {
            if let Some(entry) = existing.get(&file.path) {
                if entry.entry_type != "file"
                    || entry.sha != file.blob_sha
                    || entry.size != Some(file.size)
                {
                    return Err(QaError::EvidenceVerification(format!(
                        "existing immutable evidence blob differs at '{}'",
                        file.path,
                    )));
                }
            } else {
                missing.push(file);
            }
        }
        Ok(missing)
    }

    async fn create_commit(
        &self,
        parent: &str,
        missing: &[&PlannedEvidenceImage],
    ) -> QaResult<String> {
        let git_path = format!("/repos/{}/git", self.repo);
        let opts = RequestOptions::with_priority(Priority::Normal);
        let parent_commit: GitCommitResponse = self
            .client
            .get(
                self.token,
                &format!("{git_path}/commits/{parent}"),
                opts.clone(),
            )
            .await?;
        let tree: ShaResp = self
            .client
            .post(
                self.token,
                &format!("{git_path}/trees"),
                &CreateTreeBody {
                    base_tree: evidence_sha(&parent_commit.tree.sha, "base tree")?,
                    tree: missing
                        .iter()
                        .map(|file| TreeEntryBody {
                            path: file.path.clone(),
                            mode: "100644",
                            entry_type: "blob",
                            sha: file.blob_sha.clone(),
                        })
                        .collect(),
                },
                opts.clone(),
            )
            .await?;
        let commit: ShaResp = self
            .client
            .post(
                self.token,
                &format!("{git_path}/commits"),
                &CreateCommitBody {
                    message: format!("qa: publish {} evidence image(s)", missing.len()),
                    tree: tree.sha,
                    parents: vec![parent.to_owned()],
                },
                opts,
            )
            .await?;
        evidence_sha(&commit.sha, "commit")
    }

    async fn upload_blobs(
        &self,
        files: &[&PlannedEvidenceImage],
        concurrency: usize,
    ) -> QaResult<()> {
        let mut tasks = JoinSet::new();
        for file in files {
            if tasks.len() >= concurrency {
                finish_upload(tasks.join_next().await)?;
            }
            let client = Arc::clone(self.client);
            let token = self.token.clone();
            let path = format!("/repos/{}/git/blobs", self.repo);
            let name = file.path.clone();
            let expected = file.blob_sha.clone();
            let body = CreateBlobBody {
                content: BASE64_STANDARD.encode(&file.bytes),
                encoding: "base64",
            };
            tasks.spawn(async move {
                let response: ShaResp = client
                    .post(
                        &token,
                        &path,
                        &body,
                        RequestOptions::with_priority(Priority::Normal),
                    )
                    .await?;
                if response.sha != expected {
                    return Err(QaError::EvidenceVerification(format!(
                        "uploaded blob SHA mismatch for '{name}': expected {expected}, got {}",
                        response.sha,
                    )));
                }
                Ok(())
            });
        }
        while let Some(result) = tasks.join_next().await {
            finish_upload(Some(result))?;
        }
        Ok(())
    }
}

fn finish_upload(result: Option<Result<QaResult<()>, tokio::task::JoinError>>) -> QaResult<()> {
    match result {
        Some(Ok(result)) => result,
        Some(Err(error)) => Err(QaError::EvidenceVerification(format!(
            "upload task failed: {error}"
        ))),
        None => Ok(()),
    }
}

fn evidence_sha(sha: &str, field: &str) -> QaResult<String> {
    validate_commit_sha(sha).map_err(|error| {
        QaError::EvidenceVerification(format!("invalid evidence {field} SHA: {error}"))
    })
}
