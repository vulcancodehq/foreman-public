use std::collections::{BTreeMap, BTreeSet};

use foreman_git::RepoSlug;
use foreman_github::{GitHubClient, Priority, RequestOptions, SecretString};
use foreman_protocol::encode_path_segments;

use super::{ContentEntry, validate_sha_field};
use crate::error::{QaError, QaResult};
use crate::publish::{PublishedEvidenceFile, validate_evidence_file_path};

pub(crate) struct EvidenceRef<'a> {
    pub repo: &'a str,
    pub commit: &'a str,
}

fn parent_dir(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

/// Lists all unique parent directories of `paths` at `commit` in `evidence_repo` using the
/// caller's evidence App token.
pub(crate) async fn list_evidence_dirs(
    github: &GitHubClient,
    evidence_token: &SecretString,
    reference: EvidenceRef<'_>,
    paths: &[&str],
    allow_missing: bool,
) -> QaResult<BTreeMap<String, ContentEntry>> {
    let EvidenceRef {
        repo: evidence_repo,
        commit,
    } = reference;
    let dirs: BTreeSet<&str> = paths.iter().map(|path| parent_dir(path)).collect();
    let mut map = BTreeMap::new();
    let opts = RequestOptions::with_priority(Priority::Normal);

    for dir in dirs {
        let endpoint = if dir.is_empty() {
            format!("/repos/{evidence_repo}/contents?ref={commit}")
        } else {
            let encoded_dir = encode_path_segments(dir);
            format!("/repos/{evidence_repo}/contents/{encoded_dir}?ref={commit}")
        };
        match github
            .get::<Vec<ContentEntry>>(evidence_token, &endpoint, opts.clone())
            .await
        {
            Ok(entries) => {
                if entries.len() >= 1000 {
                    return Err(QaError::EvidenceVerification(format!(
                        "evidence directory listing truncated at '{dir}'"
                    )));
                }
                for entry in entries {
                    if map.insert(entry.path.clone(), entry).is_some() {
                        return Err(QaError::EvidenceVerification(format!(
                            "ambiguous duplicate directory entry in '{dir}'"
                        )));
                    }
                }
            }
            Err(err) if allow_missing && err.status_code() == Some(404) => continue,
            Err(err) => return Err(QaError::GitHub(err)),
        }
    }
    Ok(map)
}

/// Verifies every expected evidence file exists at `commit` in `evidence_repo` with exact
/// file type, blob SHA-1, and byte size, using the caller's evidence App token.
pub async fn verify_evidence_readback(
    github: &GitHubClient,
    evidence_token: &SecretString,
    evidence_repo: &str,
    commit: &str,
    expected: &[PublishedEvidenceFile],
) -> QaResult<()> {
    let evidence_slug = RepoSlug::parse(evidence_repo).map_err(|err| QaError::InvalidInput {
        field: "evidence_repo",
        detail: err.to_string(),
    })?;
    let commit = validate_sha_field("commit", commit)?;
    for file in expected {
        validate_evidence_file_path(&file.path)?;
    }
    let entries = list_evidence_dirs(
        github,
        evidence_token,
        EvidenceRef {
            repo: evidence_slug.as_str(),
            commit: &commit,
        },
        &expected.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(),
        false,
    )
    .await?;
    for file in expected {
        let Some(entry) = entries.get(&file.path) else {
            return Err(QaError::EvidenceVerification(format!(
                "evidence read-back missing file '{}' at commit {commit}",
                file.path
            )));
        };
        if entry.entry_type != "file" || entry.sha != file.blob_sha || entry.size != Some(file.size)
        {
            return Err(QaError::EvidenceVerification(format!(
                "evidence read-back mismatch for '{}' at commit {commit}",
                file.path
            )));
        }
    }
    Ok(())
}
