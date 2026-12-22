//! Canonical pure-std domain validators, repository slugs, and RFC 3986 percent-encoding
//! shared across Foreman daemons, libraries, and CLIs.

use std::fmt::{self, Write as _};

use sha2::{Digest, Sha256};
use std::str::FromStr;

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use thiserror::Error;

/// Maximum byte length of either segment (`owner` or `name`) in a [`RepoSlug`].
pub const MAX_SLUG_SEGMENT_LEN: usize = 100;

/// Maximum byte length of opaque identifiers (`job_id`, `loop_id`, `finding_id`, etc.).
pub const MAX_ID_BYTES: usize = 128;

/// Maximum byte length of a single-line `failed_check` name.
pub const MAX_FAILED_CHECK_BYTES: usize = 256;

/// RFC 3986 unreserved character set (`ALPHA / DIGIT / "-" / "." / "_" / "~"`).
pub const RFC3986_UNRESERVED: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// Percent-encodes `input` using uppercase RFC 3986 unreserved rules.
pub fn percent_encode_rfc3986(input: &str) -> String {
    utf8_percent_encode(input, RFC3986_UNRESERVED).to_string()
}

/// Percent-encodes each `/`-separated path or ref segment individually using RFC 3986 unreserved rules.
pub fn encode_path_segments(path: &str) -> String {
    path.split('/')
        .map(percent_encode_rfc3986)
        .collect::<Vec<_>>()
        .join("/")
}

/// Reason a repository slug failed validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum SlugValidationError {
    #[error("must contain exactly two slash-separated segments (owner/name)")]
    MalformedFormat,
    #[error("owner and name segments must not be empty")]
    EmptySegment,
    #[error("segment must not be '.' or '..'")]
    DotSegment,
    #[error("segment contains a forbidden character")]
    ForbiddenCharacter,
    #[error("segment exceeds maximum allowed length")]
    TooLong,
}

/// Structured error returned when parsing a [`RepoSlug`] fails.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("invalid repository slug {input:?}: {reason}")]
pub struct RepoSlugError {
    pub input: String,
    pub reason: SlugValidationError,
}

/// Reason a git ref, path, or remote URL failed input validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum RefValidationError {
    #[error("value must not be empty")]
    Empty,
    #[error("value must not start with '-'")]
    LeadingDash,
    #[error("value contains NUL, whitespace, or a control character")]
    ForbiddenCharacter,
    #[error("value contains disallowed path traversal")]
    PathTraversal,
    #[error("remote URL must not embed credentials; pass GitHttpAuth instead")]
    EmbeddedCredentials,
}

/// Reason a `failed_check` name failed validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum FailedCheckError {
    #[error("must be a single-line bounded string")]
    TooLongOrMultiline,
    #[error("must not be empty")]
    Empty,
    #[error("must not be \"Visual QA\"")]
    VisualQaReserved,
}

/// Validated GitHub-style `owner/name` repository slug.
///
/// Rejects empty segments, `.` / `..`, path separators, NUL bytes, whitespace,
/// control characters, segments longer than [`MAX_SLUG_SEGMENT_LEN`], and any
/// character outside `[A-Za-z0-9._-]`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RepoSlug {
    full: String,
    slash_index: usize,
}

impl RepoSlug {
    /// Parses and validates an `"owner/name"` repository slug.
    pub fn parse(input: &str) -> Result<Self, RepoSlugError> {
        let Some((owner, name)) = input.split_once('/') else {
            return Err(RepoSlugError {
                input: input.to_owned(),
                reason: SlugValidationError::MalformedFormat,
            });
        };
        if name.contains('/') {
            return Err(RepoSlugError {
                input: input.to_owned(),
                reason: SlugValidationError::MalformedFormat,
            });
        }
        validate_slug_segment(owner, input)?;
        validate_slug_segment(name, input)?;
        Ok(Self {
            full: format!("{owner}/{name}"),
            slash_index: owner.len(),
        })
    }

    /// Constructs a validated slug from separate `owner` and `name` segments.
    pub fn new(owner: &str, name: &str) -> Result<Self, RepoSlugError> {
        let combined = format!("{owner}/{name}");
        validate_slug_segment(owner, &combined)?;
        validate_slug_segment(name, &combined)?;
        Ok(Self {
            slash_index: owner.len(),
            full: combined,
        })
    }

    /// Returns the owner segment.
    pub fn owner(&self) -> &str {
        &self.full[..self.slash_index]
    }

    /// Returns the repository name segment.
    pub fn name(&self) -> &str {
        &self.full[self.slash_index + 1..]
    }

    /// Returns the full `"owner/name"` string.
    pub fn as_str(&self) -> &str {
        &self.full
    }

    /// Returns the ASCII-lowercased `"owner/name"` key for case-insensitive matching.
    pub fn canonical_key(&self) -> String {
        self.full.to_ascii_lowercase()
    }

    /// Returns a lowercased copy suitable for deterministic case-insensitive filesystem layouts.
    pub fn canonical(&self) -> Self {
        Self {
            full: self.full.to_ascii_lowercase(),
            slash_index: self.slash_index,
        }
    }

    /// Compares two slugs case-insensitively on ASCII characters.
    pub fn eq_canonical(&self, other: &Self) -> bool {
        self.full.eq_ignore_ascii_case(&other.full)
    }
}

fn validate_slug_segment(segment: &str, full_input: &str) -> Result<(), RepoSlugError> {
    let err = |reason| RepoSlugError {
        input: full_input.to_owned(),
        reason,
    };
    if segment.is_empty() {
        return Err(err(SlugValidationError::EmptySegment));
    }
    if segment.len() > MAX_SLUG_SEGMENT_LEN {
        return Err(err(SlugValidationError::TooLong));
    }
    if segment == "." || segment == ".." {
        return Err(err(SlugValidationError::DotSegment));
    }
    if !segment
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        return Err(err(SlugValidationError::ForbiddenCharacter));
    }
    Ok(())
}

impl fmt::Display for RepoSlug {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.full)
    }
}

impl FromStr for RepoSlug {
    type Err = RepoSlugError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl Serialize for RepoSlug {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.full)
    }
}

impl<'de> Deserialize<'de> for RepoSlug {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// Returns `true` when `s` has exact length `expected` and contains only lowercase ASCII hex (`0-9a-f`).
pub fn is_hex_len(s: &str, expected: usize) -> bool {
    s.len() == expected && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Returns `true` when `s` is a 40-character ASCII hexadecimal SHA (case-insensitive).
pub fn is_sha40(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Returns `true` when `s` is a 64-character lowercase hexadecimal SHA-256 digest.
pub fn is_sha256_hex(s: &str) -> bool {
    is_hex_len(s, 64)
}

/// Computes the 64-character lowercase hexadecimal SHA-256 digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Hashes JSON with object keys sorted recursively and array order preserved.
pub fn canonical_json_digest(value: &Value) -> String {
    let mut canonical = value.clone();
    canonical.sort_all_objects();
    let serialized = serde_json::to_string(&canonical).unwrap_or_default();
    sha256_hex(serialized.as_bytes())
}

/// Validates a 40-character hexadecimal git commit SHA and returns its canonical lowercase form.
pub fn validate_commit_sha(sha: &str) -> Option<String> {
    is_sha40(sha).then(|| sha.to_ascii_lowercase())
}

/// Returns `true` when `oid` is a valid lowercase Git SHA-1 (40 hex) or SHA-256 (64 hex) object ID.
pub fn is_git_oid(oid: &str) -> bool {
    is_hex_len(oid, 40) || is_hex_len(oid, 64)
}

/// Returns `true` when `sha` is non-empty and consists solely of ASCII `'0'` characters.
pub fn is_zero_sha(sha: &str) -> bool {
    !sha.is_empty() && sha.bytes().all(|b| b == b'0')
}

/// Validates a non-empty CLI token that cannot begin with `'-'` or contain any char matching `reject`.
pub fn check_cli_token(
    value: &str,
    reject: impl Fn(char) -> bool,
) -> Result<(), RefValidationError> {
    if value.is_empty() {
        return Err(RefValidationError::Empty);
    }
    if value.starts_with('-') {
        return Err(RefValidationError::LeadingDash);
    }
    if value.chars().any(reject) {
        return Err(RefValidationError::ForbiddenCharacter);
    }
    Ok(())
}

/// Validates a git ref or refspec passed to git CLI commands, blocking option injection
/// (leading `-`) and control, NUL, whitespace, or backslash characters.
pub fn validate_git_ref(ref_name: &str) -> Result<(), RefValidationError> {
    check_cli_token(ref_name, |c| {
        c == '\0' || c.is_control() || c.is_whitespace() || c == '\\'
    })
}

/// Returns `true` when `ref_name` is a safe single git reference name (no leading `/`/`-`,
/// trailing `/`, `//`, `..`, `@{`, control/whitespace, or git rev-spec metacharacters).
pub fn is_safe_git_ref(ref_name: &str) -> bool {
    !ref_name.is_empty()
        && !ref_name.starts_with(['/', '-'])
        && !ref_name.ends_with('/')
        && !ref_name.contains("..")
        && !ref_name.contains("//")
        && !ref_name.contains("@{")
        && !ref_name.bytes().any(|b| {
            b <= 0x20 || b == 0x7f || matches!(b, b'\\' | b'~' | b'^' | b':' | b'?' | b'*' | b'[')
        })
        && ref_name
            .split('/')
            .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

/// Returns `true` when `path` is a clean relative slash-separated path without leading/trailing `/`,
/// backslashes, NUL/control bytes, or empty/`.`/`..` segments.
pub fn is_clean_relative_path(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.ends_with('/')
        && !path
            .chars()
            .any(|c| c == '\0' || c.is_control() || c == '\\')
        && path
            .split('/')
            .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

/// Validates a repository-relative path passed to git CLI commands (`cat-file`, recipe paths, etc.).
pub fn validate_repo_path(repo_path: &str) -> Result<(), RefValidationError> {
    check_cli_token(repo_path, |c| c == '\0' || c.is_control() || c == '\\')?;
    if repo_path.starts_with('/')
        || repo_path
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return Err(RefValidationError::PathTraversal);
    }
    Ok(())
}

/// Returns `true` when `value` is a safe bounded ASCII graphic identifier (1..=128 bytes,
/// not `.` or `..`, and containing no `/` or `\`).
pub fn validate_id(value: &str) -> bool {
    (1..=MAX_ID_BYTES).contains(&value.len())
        && value != "."
        && value != ".."
        && value
            .bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b'/' | b'\\'))
}

/// Validates a `failed_check` name passed to `reviewer.review` or `pair review`.
pub fn validate_failed_check(value: &str) -> Result<(), FailedCheckError> {
    if value.len() > MAX_FAILED_CHECK_BYTES || value.contains(['\0', '\r', '\n']) {
        return Err(FailedCheckError::TooLongOrMultiline);
    }
    let normalized = value.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty() {
        return Err(FailedCheckError::Empty);
    }
    if normalized.eq_ignore_ascii_case("visual qa") {
        return Err(FailedCheckError::VisualQaReserved);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_slug_and_sha_and_id_validators() {
        let slug = RepoSlug::parse("VulcanCodeHQ/Foreman").unwrap();
        assert_eq!(slug.owner(), "VulcanCodeHQ");
        assert_eq!(slug.name(), "Foreman");
        assert_eq!(slug.canonical_key(), "vulcancodehq/foreman");
        assert!(
            RepoSlug::parse(&format!("{}/repo", "a".repeat(MAX_SLUG_SEGMENT_LEN + 1))).is_err()
        );

        let sha = "A".repeat(40);
        assert!(is_sha40(&sha));
        assert!(!is_hex_len(&sha, 40));
        assert_eq!(validate_commit_sha(&sha), Some("a".repeat(40)));
        assert!(is_sha256_hex(&"0".repeat(64)));
        assert!(is_git_oid(&"f".repeat(40)));
        assert!(is_git_oid(&"f".repeat(64)));
        assert!(is_zero_sha(&"0".repeat(40)));
        assert!(!is_zero_sha(""));

        assert!(is_safe_git_ref("feat/123-fix"));
        assert!(!is_safe_git_ref("../secret"));
        assert!(!is_safe_git_ref("-flag"));
        assert!(validate_repo_path("src/lib.rs").is_ok());
        assert_eq!(
            validate_repo_path("../secret"),
            Err(RefValidationError::PathTraversal)
        );
        assert!(validate_id("job-123_abc"));
        assert!(!validate_id(".."));
        assert!(!validate_id("a/b"));
        assert_eq!(
            validate_failed_check("  Visual   QA "),
            Err(FailedCheckError::VisualQaReserved)
        );
        assert_eq!(
            percent_encode_rfc3986("feat/123 fix~1"),
            "feat%2F123%20fix~1"
        );
        assert_eq!(encode_path_segments("a/b c/d.png"), "a/b%20c/d.png");
    }
}
