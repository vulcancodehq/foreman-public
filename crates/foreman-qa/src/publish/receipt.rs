use std::collections::BTreeSet;

use foreman_git::{RepoSlug, validate_commit_sha};
use serde::{Deserialize, Serialize};

use crate::diff::{PixelBox, sha256_hex};
use crate::error::{QaError, QaResult};
use crate::github_evidence::{validate_pr_head, validate_sha_field};
use crate::vision::{QaSeverity, QaVerdict, fold_verdicts};

/// Returns `true` if `value` is a 64-character lowercase hexadecimal digest.
pub fn is_hex_64(value: &str) -> bool {
    foreman_protocol::is_sha256_hex(value)
}

/// Returns `true` if `value` is a safe run identifier (`[A-Za-z0-9][A-Za-z0-9.-]*`, not `.` or `..`).
pub fn is_safe_run_name(value: &str) -> bool {
    !value.is_empty()
        && value != "."
        && value != ".."
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, strum::IntoStaticStr)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[strum(serialize_all = "SCREAMING_SNAKE_CASE")]
pub enum ReviewEvent {
    Approve,
    RequestChanges,
    Comment,
}

impl ReviewEvent {
    pub fn as_str(self) -> &'static str {
        self.into()
    }

    pub const fn from_verdict(verdict: QaVerdict) -> Self {
        match verdict {
            QaVerdict::Passed => Self::Approve,
            QaVerdict::Failed => Self::RequestChanges,
            QaVerdict::Blocked | QaVerdict::Inconclusive => Self::Comment,
        }
    }

    pub const fn expected_review_state(self) -> &'static str {
        match self {
            Self::Approve => "APPROVED",
            Self::RequestChanges => "CHANGES_REQUESTED",
            Self::Comment => "COMMENTED",
        }
    }
}

/// Round receipt entry embedded in `<!-- pair-qa-rounds:v1 sha256=... -->`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewRoundReceipt {
    pub receipt_sha256: String,
    pub review_id: String,
    pub run: String,
    pub verdict: QaVerdict,
}

/// Region pair carried by a published QA review finding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewFindingRegions {
    pub reference: PixelBox,
    pub actual: PixelBox,
}

/// Finding entry embedded in `<!-- pair-qa-findings:v1 sha256=... -->`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewFindingEntry {
    pub id: String,
    pub severity: QaSeverity,
    pub body: String,
    pub regions: ReviewFindingRegions,
}

/// Parsed content of a `<!-- pair-qa-review:v1 ... -->` PR review body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedQaReview {
    pub verdict: QaVerdict,
    pub event: ReviewEvent,
    pub rounds: Vec<ReviewRoundReceipt>,
    pub findings: Vec<ReviewFindingEntry>,
    pub evidence_commit: Option<String>,
}

/// Escapes HTML/Markdown metacharacters inside JSON string values (leaving object keys followed
/// by `:` untouched) so untrusted strings cannot break out of HTML comments or inject Markdown.
fn escape_json_string_values(raw_json: &str) -> String {
    let bytes = raw_json.as_bytes();
    let mut out = String::with_capacity(raw_json.len());
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] != b'"' {
            let Some(ch) = raw_json[i..].chars().next() else {
                break;
            };
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        let start = i;
        i += 1;
        while i < bytes.len() {
            if bytes[i] == b'\\' {
                i = (i + 2).min(bytes.len());
            } else if bytes[i] == b'"' {
                i += 1;
                break;
            } else {
                i += 1;
            }
        }
        let token = &raw_json[start..i];
        let is_object_key = bytes.get(i) == Some(&b':');
        if is_object_key {
            out.push_str(token);
        } else {
            out.push('"');
            let inner = &token[1..token.len().saturating_sub(1)];
            let mut chars = inner.chars();
            while let Some(c) = chars.next() {
                if c == '\\' {
                    out.push('\\');
                    if let Some(next) = chars.next() {
                        out.push(next);
                    }
                } else if matches!(
                    c,
                    '<' | '>'
                        | '&'
                        | '['
                        | ']'
                        | '('
                        | ')'
                        | '*'
                        | '_'
                        | '`'
                        | '!'
                        | '#'
                        | '|'
                        | '~'
                        | '{'
                        | '}'
                        | '+'
                        | '$'
                        | ':'
                        | '/'
                        | '-'
                ) {
                    use std::fmt::Write as _;
                    let _ = write!(out, "\\u{:04x}", c as u32);
                } else {
                    out.push(c);
                }
            }
            out.push('"');
        }
    }
    out
}

fn validate_review_rounds(rounds: &[ReviewRoundReceipt]) -> QaResult<()> {
    if rounds.is_empty() || rounds.len() > 32 {
        return Err(QaError::InvalidInput {
            field: "rounds",
            detail: format!("expected 1..=32 QA rounds, got {}", rounds.len()),
        });
    }
    let mut seen = BTreeSet::new();
    for r in rounds {
        if !is_hex_64(&r.review_id) {
            return Err(QaError::InvalidInput {
                field: "rounds.review_id",
                detail: format!("review_id '{}' must be 64 lowercase hex chars", r.review_id),
            });
        }
        if !is_hex_64(&r.receipt_sha256) {
            return Err(QaError::InvalidInput {
                field: "rounds.receipt_sha256",
                detail: format!(
                    "receipt_sha256 '{}' must be 64 lowercase hex chars",
                    r.receipt_sha256
                ),
            });
        }
        if !is_safe_run_name(&r.run) {
            return Err(QaError::InvalidInput {
                field: "rounds.run",
                detail: format!("unsafe QA run name '{}'", r.run),
            });
        }
        if !seen.insert((r.review_id.as_str(), r.run.as_str())) {
            return Err(QaError::InvalidInput {
                field: "rounds",
                detail: format!("duplicate round ({}, {})", r.review_id, r.run),
            });
        }
    }
    Ok(())
}

pub struct ReviewBody<'a> {
    pub repo: &'a str,
    pub pr: u64,
    pub head_sha: &'a str,
    pub verdict: QaVerdict,
    pub rounds: &'a [ReviewRoundReceipt],
    pub findings: &'a [ReviewFindingEntry],
    pub evidence_commit: Option<&'a str>,
}

/// Formats a consolidated PR review body with HTML/Markdown-safe JSON escaping and verified
/// `pair-qa-review:v1`, `pair-qa-rounds:v1`, `pair-qa-findings:v1`, and optional
/// `pair-qa-evidence:v1` SHA-256 receipt blocks.
pub fn format_qa_review_body(input: ReviewBody<'_>) -> QaResult<String> {
    let ReviewBody {
        repo,
        pr,
        head_sha,
        verdict,
        rounds,
        findings,
        evidence_commit,
    } = input;
    let (repo_slug, head) = validate_pr_head(repo, pr, head_sha)?;
    let evidence_sha = evidence_commit
        .map(|sha| validate_sha_field("evidence_commit", sha))
        .transpose()?;
    validate_review_rounds(rounds)?;

    #[derive(Serialize)]
    struct RoundsEnvelope<'a> {
        rounds: &'a [ReviewRoundReceipt],
    }
    #[derive(Serialize)]
    struct FindingsEnvelope<'a> {
        findings: &'a [ReviewFindingEntry],
    }
    #[derive(Serialize)]
    struct EvidenceEnvelope<'a> {
        commit: &'a str,
    }

    let rounds_json =
        escape_json_string_values(&serde_json::to_string(&RoundsEnvelope { rounds })?);
    let rounds_sha = sha256_hex(rounds_json.as_bytes());
    let findings_json =
        escape_json_string_values(&serde_json::to_string(&FindingsEnvelope { findings })?);
    let findings_sha = sha256_hex(findings_json.as_bytes());

    let mut body = String::new();
    body.push_str(&format!(
        "<!-- pair-qa-review:v1 repo={} pr={pr} head={head} -->\n",
        repo_slug.as_str()
    ));
    body.push_str(&format!(
        "### Visual QA: `{}` ({} round(s), {} finding(s))\n",
        verdict.as_str(),
        rounds.len(),
        findings.len()
    ));
    if let Some(ref commit) = evidence_sha {
        let ev_json =
            escape_json_string_values(&serde_json::to_string(&EvidenceEnvelope { commit })?);
        let ev_sha = sha256_hex(ev_json.as_bytes());
        body.push_str(&format!("\nEvidence commit: `{commit}`\n"));
        body.push_str(&format!(
            "<!-- pair-qa-evidence:v1 sha256={ev_sha} -->\n{ev_json}\n"
        ));
    }
    body.push_str(&format!(
        "\n<!-- pair-qa-rounds:v1 sha256={rounds_sha} -->\n{rounds_json}\n"
    ));
    body.push_str(&format!(
        "<!-- pair-qa-findings:v1 sha256={findings_sha} -->\n{findings_json}\n"
    ));
    Ok(body)
}

/// Parses and checksum-verifies a `<!-- pair-qa-review:v1 ... -->` review body for `(repo, pr, head_sha)`.
pub fn parse_qa_review_body(
    body: &str,
    repo: &str,
    pr: u64,
    head_sha: &str,
    review_state: &str,
) -> Option<ParsedQaReview> {
    if pr == 0 {
        return None;
    }
    let repo_slug = RepoSlug::parse(repo).ok()?;
    let head = validate_commit_sha(head_sha).ok()?;
    let expected_header = format!(
        "<!-- pair-qa-review:v1 repo={} pr={pr} head={head} -->",
        repo_slug.as_str()
    );
    let lines: Vec<&str> = body.lines().collect();
    if lines
        .iter()
        .filter(|line| line.eq_ignore_ascii_case(&expected_header))
        .count()
        != 1
    {
        return None;
    }

    let rounds_json = extract_signed_marker_json(&lines, "rounds")?;
    let findings_json = extract_signed_marker_json(&lines, "findings")?;

    #[derive(Deserialize)]
    struct RoundsEnvelope {
        rounds: Vec<ReviewRoundReceipt>,
    }
    #[derive(Deserialize)]
    struct FindingsEnvelope {
        findings: Vec<ReviewFindingEntry>,
    }
    #[derive(Deserialize)]
    struct EvidenceEnvelope {
        commit: String,
    }

    let rounds = serde_json::from_str::<RoundsEnvelope>(rounds_json)
        .ok()?
        .rounds;
    let findings = serde_json::from_str::<FindingsEnvelope>(findings_json)
        .ok()?
        .findings;
    validate_review_rounds(&rounds).ok()?;

    let evidence_commit = if lines
        .iter()
        .any(|line| line.starts_with("<!-- pair-qa-evidence:"))
    {
        let ev_json = extract_signed_marker_json(&lines, "evidence")?;
        let env = serde_json::from_str::<EvidenceEnvelope>(ev_json).ok()?;
        let sha = validate_commit_sha(&env.commit).ok()?.to_owned();
        Some(sha)
    } else {
        None
    };

    let verdicts: Vec<QaVerdict> = rounds.iter().map(|r| r.verdict).collect();
    let verdict = fold_verdicts(&verdicts);
    let event = ReviewEvent::from_verdict(verdict);
    if review_state != event.expected_review_state() {
        return None;
    }

    Some(ParsedQaReview {
        verdict,
        event,
        rounds,
        findings,
        evidence_commit,
    })
}

fn extract_signed_marker_json<'a>(lines: &[&'a str], name: &str) -> Option<&'a str> {
    let prefix = format!("<!-- pair-qa-{name}:");
    let mut matches = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        if line.starts_with(&prefix) {
            matches.push((*line, lines.get(idx + 1).copied()?));
        }
    }
    if matches.len() != 1 {
        return None;
    }
    let (marker_line, json_line) = matches[0];
    let expected = format!(
        "<!-- pair-qa-{name}:v1 sha256={} -->",
        sha256_hex(json_line.as_bytes())
    );
    if marker_line != expected {
        return None;
    }
    Some(json_line)
}
