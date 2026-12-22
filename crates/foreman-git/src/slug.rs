//! Validated repository slugs, commit SHAs, git refs, and repo-relative paths.
//!
//! Canonical domain validation lives in [`foreman_protocol::ids`]; this module re-exports
//! [`RepoSlug`] and adapts validation failures to [`GitError`].

pub use foreman_protocol::RepoSlug;
use foreman_protocol::{
    check_cli_token, validate_commit_sha as proto_validate_commit_sha,
    validate_git_ref as proto_validate_git_ref, validate_repo_path as proto_validate_repo_path,
};

use crate::error::{GitError, GitResult, RefValidationError};

/// Validates a full 40-character hexadecimal git object SHA and returns its
/// canonical lowercase representation.
pub fn validate_commit_sha(sha: &str) -> GitResult<String> {
    proto_validate_commit_sha(sha).ok_or_else(|| GitError::InvalidSha {
        input: sha.to_owned(),
    })
}

/// Validates a git ref or refspec passed to git CLI commands, blocking option
/// injection (leading `-`) and control/whitespace characters.
pub fn validate_git_ref(ref_name: &str) -> GitResult<()> {
    proto_validate_git_ref(ref_name).map_err(|reason| GitError::InvalidRef {
        input: ref_name.to_owned(),
        reason,
    })
}

/// Redacts any embedded userinfo credentials (`scheme://userinfo@host`) inside
/// URLs or diagnostic strings, including userinfo containing punctuation, quotes,
/// apostrophes, whitespace, or newlines, so tokens never leak in errors or logs.
pub fn redact_url_credentials(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0;

    while let Some(rel_sep) = input[cursor..].find("://") {
        let authority_start = cursor + rel_sep + 3;
        out.push_str(&input[cursor..authority_start]);

        let rest = &input[authority_start..];
        let authority_len = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let authority = &rest[..authority_len];

        if let Some(at_pos) = authority.rfind('@') {
            out.push_str("[REDACTED]");
            out.push_str(&authority[at_pos..]);
        } else {
            out.push_str(authority);
        }

        cursor = authority_start + authority_len;
    }

    out.push_str(&input[cursor..]);
    out
}

pub(crate) fn url_has_embedded_credentials(remote_url: &str) -> bool {
    let Some(sep) = remote_url.find("://") else {
        return false;
    };
    let scheme = &remote_url[..sep];
    let rest = &remote_url[sep + 3..];
    let authority_len = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_len];
    let Some(at_pos) = authority.rfind('@') else {
        return false;
    };
    let userinfo = &authority[..at_pos];
    if matches!(
        scheme.to_ascii_lowercase().as_str(),
        "ssh" | "git+ssh" | "ssh+git"
    ) {
        userinfo.is_empty() || userinfo.contains(':')
    } else {
        true
    }
}

/// Validates a git remote URL or local mirror source path, rejecting option
/// injection, embedded credentials, and NUL/control characters.
pub fn validate_remote_url(remote_url: &str) -> GitResult<()> {
    check_cli_token(remote_url, |c| {
        c == '\0' || c.is_control() || matches!(c, '\n' | '\r')
    })
    .map_err(|reason| GitError::InvalidRemoteUrl {
        input: redact_url_credentials(remote_url),
        reason,
    })?;
    if url_has_embedded_credentials(remote_url) {
        return Err(GitError::InvalidRemoteUrl {
            input: redact_url_credentials(remote_url),
            reason: RefValidationError::EmbeddedCredentials,
        });
    }
    Ok(())
}

/// Validates a repository-relative path used with git object queries (`cat-file`).
pub fn validate_repo_path(repo_path: &str) -> GitResult<()> {
    proto_validate_repo_path(repo_path).map_err(|reason| GitError::InvalidRepoPath {
        input: repo_path.to_owned(),
        reason,
    })
}
