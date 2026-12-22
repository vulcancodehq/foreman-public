use std::collections::{BTreeMap, BTreeSet};

use foreman_git::RepoSlug;
use serde::{Deserialize, Serialize};

use crate::diff::git_blob_sha1;
use crate::error::{QaError, QaResult};

pub const MAX_EVIDENCE_IMAGES_PER_HEAD: usize = 64;

/// Validates `evidence_repo` as a well-formed `owner/name` distinct from `product_repo`
/// (case-insensitively).
pub fn validate_evidence_repo(evidence_repo: &str, product_repo: &str) -> QaResult<RepoSlug> {
    let evidence_slug = RepoSlug::parse(evidence_repo).map_err(|err| {
        QaError::InvalidEvidenceRepo(format!(
            "invalid evidence repository '{evidence_repo}': {err}"
        ))
    })?;
    let product_slug = RepoSlug::parse(product_repo).map_err(|err| {
        QaError::InvalidEvidenceRepo(format!(
            "invalid product repository '{product_repo}': {err}"
        ))
    })?;
    if evidence_slug
        .as_str()
        .eq_ignore_ascii_case(product_slug.as_str())
    {
        return Err(QaError::InvalidEvidenceRepo(format!(
            "evidence repository '{}' must differ from product repository '{}'",
            evidence_slug.as_str(),
            product_slug.as_str()
        )));
    }
    Ok(evidence_slug)
}

/// Input image attached to a QA round for evidence publication planning.
#[derive(Debug, Clone)]
pub struct EvidenceImageInput {
    /// Relative path inside the evidence repository (e.g. `org/repo/pr-1/<head>/<review>/<run>/actual.png`).
    pub repo_path: String,
    pub bytes: Vec<u8>,
    /// Primary images (reference/actual/marked pairs) are prioritized over extra screenshots.
    pub primary: bool,
}

/// Planned evidence file with precomputed Git blob SHA-1 and byte size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedEvidenceImage {
    pub path: String,
    pub blob_sha: String,
    pub size: usize,
    pub bytes: Vec<u8>,
}

impl PlannedEvidenceImage {
    pub(super) fn to_published(&self) -> PublishedEvidenceFile {
        PublishedEvidenceFile {
            path: self.path.clone(),
            blob_sha: self.blob_sha.clone(),
            size: self.size,
        }
    }
}

/// Published evidence file metadata recorded in receipts and SQLite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishedEvidenceFile {
    pub path: String,
    pub blob_sha: String,
    pub size: usize,
}

/// Outcome of [`super::publish_evidence_images_with`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceUploadOutcome {
    pub repository: String,
    pub commit: String,
    pub files: Vec<PublishedEvidenceFile>,
    pub uploaded_blobs: usize,
    pub reused_blobs: usize,
}

/// Plans up to [`MAX_EVIDENCE_IMAGES_PER_HEAD`] evidence images, computing Git blob SHA-1 digests
/// and deduplicating by normalized repository path.
pub fn plan_evidence_images(inputs: &[EvidenceImageInput]) -> QaResult<Vec<PlannedEvidenceImage>> {
    plan_owned_evidence_images(inputs.iter().cloned())
}

pub(crate) fn plan_owned_evidence_images(
    inputs: impl IntoIterator<Item = EvidenceImageInput>,
) -> QaResult<Vec<PlannedEvidenceImage>> {
    let mut primary_map: BTreeMap<String, PlannedEvidenceImage> = BTreeMap::new();
    let mut extras: Vec<PlannedEvidenceImage> = Vec::new();

    for input in inputs {
        let normalized = validate_evidence_file_path(&input.repo_path)?;
        let planned = PlannedEvidenceImage {
            path: normalized.clone(),
            blob_sha: git_blob_sha1(&input.bytes),
            size: input.bytes.len(),
            bytes: input.bytes,
        };
        if input.primary {
            primary_map.insert(normalized, planned);
        } else {
            extras.push(planned);
        }
    }

    if primary_map.len() > MAX_EVIDENCE_IMAGES_PER_HEAD {
        return Err(QaError::EvidenceVerification(format!(
            "primary evidence image count {} exceeds cap of {MAX_EVIDENCE_IMAGES_PER_HEAD}",
            primary_map.len()
        )));
    }

    for extra in extras {
        if primary_map.len() >= MAX_EVIDENCE_IMAGES_PER_HEAD {
            break;
        }
        primary_map.entry(extra.path.clone()).or_insert(extra);
    }

    Ok(primary_map.into_values().collect())
}

pub(super) fn has_unsafe_url_or_path_chars(value: &str) -> bool {
    value.starts_with('/')
        || value.ends_with('/')
        || value.contains('\\')
        || value.contains("..")
        || value
            .bytes()
            .any(|b| b <= 0x20 || b == 0x7f || matches!(b, b'?' | b'#' | b'%'))
}

pub(crate) fn validate_evidence_file_path(path: &str) -> QaResult<String> {
    if !foreman_protocol::is_clean_relative_path(path) || has_unsafe_url_or_path_chars(path) {
        return Err(QaError::InvalidInput {
            field: "evidence_path",
            detail: format!("unsafe evidence file path: '{path}'"),
        });
    }
    Ok(path.to_owned())
}

pub(super) fn validate_plan(planned: &[PlannedEvidenceImage]) -> QaResult<()> {
    if planned.is_empty() {
        return Err(QaError::InvalidInput {
            field: "planned",
            detail: "at least one evidence image is required".to_owned(),
        });
    }
    if planned.len() > MAX_EVIDENCE_IMAGES_PER_HEAD {
        return Err(QaError::EvidenceVerification(format!(
            "evidence image count {} exceeds cap of {MAX_EVIDENCE_IMAGES_PER_HEAD}",
            planned.len()
        )));
    }
    let mut seen_paths = BTreeSet::new();
    for file in planned {
        let path = validate_evidence_file_path(&file.path)?;
        if path != file.path || !seen_paths.insert(path) {
            return Err(QaError::InvalidInput {
                field: "planned",
                detail: format!("invalid or duplicate evidence path '{}'", file.path),
            });
        }
        if file.size != file.bytes.len() {
            return Err(QaError::EvidenceVerification(format!(
                "evidence size mismatch for '{}': declared {}, actual {}",
                file.path,
                file.size,
                file.bytes.len()
            )));
        }
        let expected_blob_sha = git_blob_sha1(&file.bytes);
        if file.blob_sha != expected_blob_sha {
            return Err(QaError::EvidenceVerification(format!(
                "evidence blob SHA mismatch for '{}': declared {}, computed {expected_blob_sha}",
                file.path, file.blob_sha
            )));
        }
    }
    Ok(())
}
