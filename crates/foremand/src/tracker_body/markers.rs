use foreman_contract::{health, sha256::sha256_hex};
use foreman_protocol::{
    AuthorityBasis, AuthorityCheckResult, DecideParams, IncidentBinding, is_sha256_hex,
};
use serde_json::json;

use super::DecideAnswerInput;

/// Computes the exact SHA-256 hex digest of an issue body for optimistic concurrency.
pub(crate) fn body_revision(body: &str) -> String {
    sha256_hex(body.as_bytes())
}

pub(crate) fn is_question_id(s: &str) -> bool {
    s.strip_prefix('Q').is_some_and(|rest| {
        !rest.is_empty()
            && !rest.starts_with('0')
            && rest.bytes().all(|b| b.is_ascii_digit())
            && rest.parse::<u64>().is_ok_and(|n| n > 0)
    })
}

pub(crate) fn is_incident_identity(s: &str) -> bool {
    s.strip_prefix("sha256:").is_some_and(is_sha256_hex)
}

pub(crate) fn is_lowercase_slug(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.starts_with('-')
        && !s.ends_with('-')
        && !s.contains("--")
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Extracts `<issue>` from a canonical lane branch `<type>/<issue>-<slug>`.
pub(crate) fn branch_issue(branch: &str) -> Option<u64> {
    let (prefix, rest) = branch.split_once('/')?;
    if prefix.is_empty() || !prefix.bytes().all(|b| b.is_ascii_lowercase()) || rest.contains('/') {
        return None;
    }
    let (num_str, slug) = rest.split_once('-')?;
    if num_str.is_empty() || num_str.starts_with('0') || slug.is_empty() {
        return None;
    }
    num_str.parse::<u64>().ok().filter(|&n| n > 0)
}

pub(crate) fn is_incident_repair(issue_type: Option<&str>, labels: &[String]) -> bool {
    issue_type.is_some_and(|t| t.eq_ignore_ascii_case("bug"))
        && labels
            .iter()
            .any(|l| l.eq_ignore_ascii_case("priority: p0"))
}

pub(crate) fn parse_incident_markers(body: &str) -> Vec<IncidentBinding> {
    health::parse_incident_markers(body)
        .into_iter()
        .map(|marker| IncidentBinding {
            key: marker.key,
            fingerprint: marker.fingerprint,
        })
        .collect()
}

pub(crate) fn with_incident_marker(text: &str, incident: Option<&IncidentBinding>) -> String {
    let Some(inc) = incident else {
        return text.to_owned();
    };
    if text.trim().is_empty() || parse_incident_markers(text).contains(inc) {
        return text.to_owned();
    }
    format!(
        "{}\n\n{}\n",
        text.trim_end(),
        health::incident_marker(&inc.key, &inc.fingerprint)
    )
}

pub(crate) fn intake_marker(repo: &str, subject: u64, destination: &str, key: &str) -> String {
    let payload = json!([
        repo.to_ascii_lowercase(),
        subject,
        destination.to_ascii_lowercase(),
        key
    ]);
    format!(
        "<!-- foreman-intake: {} -->",
        sha256_hex(payload.to_string().as_bytes())
    )
}

pub(crate) fn decide_marker(input: DecideAnswerInput<'_>) -> String {
    let DecideAnswerInput { repo, params } = input;
    let DecideParams {
        issue,
        question,
        summary,
        body,
        basis,
        reland,
        ..
    } = params;
    let (who, basis_str) = match basis {
        AuthorityBasis::Founder => ("founder", "founder"),
        AuthorityBasis::Action { action } => ("coordinator", action.as_str()),
    };
    let mut obj = serde_json::Map::new();
    obj.insert("basis".into(), json!(basis_str));
    obj.insert("issue".into(), json!(issue));
    obj.insert("question".into(), json!(question));
    if let Some(r) = reland {
        obj.insert("reland".into(), json!(r));
    }
    obj.insert("repo".into(), json!(repo.to_ascii_lowercase()));
    obj.insert("summary".into(), json!(summary));
    obj.insert("text".into(), json!(body));
    obj.insert("who".into(), json!(who));
    let encoded = serde_json::Value::Object(obj).to_string();
    format!(
        "<!-- foreman-decide: {} -->",
        sha256_hex(encoded.as_bytes())
    )
}

/// Formats an authority receipt matching `foreman_contract::body::parse_decisions`
/// (`Authority: grant <slug> revision <rev>, action <cls>, decision <hex>`).
pub(crate) fn format_authority_receipt(check: &AuthorityCheckResult) -> String {
    let raw_id = check.grant_id.as_deref().unwrap_or("policy");
    let mut slug = String::with_capacity(raw_id.len());
    let mut last_dash = true;
    for ch in raw_id.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_lowercase() || lower.is_ascii_digit() {
            slug.push(lower);
            last_dash = false;
        } else if !last_dash {
            slug.push('-');
            last_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty() {
        slug.push_str("grant");
    }
    format!(
        "Authority: grant {slug} revision {}, action {}, decision {}",
        check.policy_revision.max(1),
        check.action.as_str(),
        check.decision_id
    )
}
