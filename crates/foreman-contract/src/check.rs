//! Signed `foreman-check:v1` records, `foreman-check-result:v1` records, and the deterministic
//! fold of an observations issue's comments into one state per check.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU64;
use std::str::FromStr;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Utc};
use foreman_protocol::{
    CheckAnomaly, CheckDetail, CheckState, CheckSummary, CheckVerdict, RepoSlug, sha256_hex,
};
use ring::rand::SystemRandom;
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};
use serde::Deserialize;
use serde_json::Value;
use thiserror::Error;

use crate::schema::{validate_check_record, validate_check_result};

const CHECK_MARKER: &str = "<!-- foreman-check:v1 ";
const RESULT_MARKER: &str = "<!-- foreman-check-result:v1 ";
const MARKER_END: &str = " -->";
const SIGNATURE_DOMAIN: &[u8] = b"foreman-check:v1\0";
const PUBLIC_KEY_PREFIX: &str = "ed25519:";
const PUBLIC_KEY_BYTES: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CheckError {
    #[error("malformed check marker: {0}")]
    Malformed(&'static str),
    #[error("the signature does not match the founder's check key")]
    Signature,
    #[error("the record names another repository")]
    WrongRepo,
    #[error("the record names another observations issue")]
    WrongAnchor,
    #[error("invalid check record: {0}")]
    Invalid(String),
    #[error("the result does not match its schedule")]
    WrongSchedule,
    #[error("invalid check key: {0}")]
    Key(&'static str),
}

/// The founder's private Ed25519 key.
pub struct CheckSigningKey(Ed25519KeyPair);

impl CheckSigningKey {
    /// Returns a new private key as a PKCS#8 document.
    pub fn generate_pkcs8() -> Result<Vec<u8>, CheckError> {
        Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())
            .map(|document| document.as_ref().to_vec())
            .map_err(|_| CheckError::Key("the system could not generate a key"))
    }

    pub fn from_pkcs8(document: &[u8]) -> Result<Self, CheckError> {
        Ed25519KeyPair::from_pkcs8(document)
            .map(Self)
            .map_err(|_| CheckError::Key("expected an Ed25519 PKCS#8 document"))
    }

    /// Returns the public key as `ed25519:<base64url>`.
    pub fn public_key(&self) -> String {
        let key = URL_SAFE_NO_PAD.encode(self.0.public_key());
        format!("{PUBLIC_KEY_PREFIX}{key}")
    }
}

/// A pinned Ed25519 public key, written `ed25519:<base64url>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckPublicKey([u8; PUBLIC_KEY_BYTES]);

impl FromStr for CheckPublicKey {
    type Err = CheckError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        raw.strip_prefix(PUBLIC_KEY_PREFIX)
            .and_then(|key| URL_SAFE_NO_PAD.decode(key).ok())
            .and_then(|key| key.try_into().ok())
            .map(Self)
            .ok_or(CheckError::Key("expected ed25519:<base64url public key>"))
    }
}

/// What motivated a check. It grants no authority.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct CheckRefs {
    #[serde(default)]
    pub pr: Option<u64>,
    #[serde(default)]
    pub issue: Option<u64>,
    #[serde(default)]
    pub commit: Option<String>,
    #[serde(default)]
    pub doc: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct CheckSchedule {
    pub check_id: String,
    pub not_before: String,
    pub deadline: String,
    pub target_issue: Option<u64>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub refs: Option<CheckRefs>,
    pub spec: Value,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum CheckRecord {
    Schedule(CheckSchedule),
    Cancel { check_id: String },
}

impl CheckRecord {
    /// Validates a `foreman-check:v1` record offline, including the order of its times.
    pub fn parse(payload: &Value) -> Result<Self, CheckError> {
        validate_check_record(payload).map_err(CheckError::Invalid)?;
        let record =
            Self::deserialize(payload).map_err(|error| CheckError::Invalid(error.to_string()))?;
        if let Self::Schedule(schedule) = &record
            && parse_time(&schedule.not_before)? > parse_time(&schedule.deadline)?
        {
            return Err(CheckError::Invalid("not_before is after deadline".into()));
        }
        Ok(record)
    }

    pub fn check_id(&self) -> &str {
        match self {
            Self::Schedule(schedule) => &schedule.check_id,
            Self::Cancel { check_id } => check_id,
        }
    }
}

/// A record whose signature, repository, anchor and contents were verified.
#[derive(Debug, Clone, PartialEq)]
pub struct VerifiedCheck {
    pub record: CheckRecord,
    pub payload: Value,
    /// SHA-256 of the canonical payload; a result names it as `schedule_digest`.
    pub digest: String,
}

fn parse_time(raw: &str) -> Result<DateTime<Utc>, CheckError> {
    raw.parse()
        .map_err(|_| CheckError::Invalid(format!("{raw} is not an RFC 3339 time")))
}

/// Serializes `payload` with sorted keys, refusing numbers that do not survive a round trip.
fn canonical_bytes(payload: &Value) -> Result<Vec<u8>, CheckError> {
    let encode = |value: &Value| {
        let mut value = value.clone();
        value.sort_all_objects();
        serde_json::to_vec(&value).map_err(|error| CheckError::Invalid(error.to_string()))
    };
    let bytes = encode(payload)?;
    let reread = serde_json::from_slice(&bytes)
        .map_err(|_| CheckError::Malformed("the payload is not JSON"))?;
    if encode(&reread)? != bytes {
        return Err(CheckError::Invalid(
            "a number has no exact JSON form".into(),
        ));
    }
    Ok(bytes)
}

fn signed_bytes(payload: &[u8]) -> Vec<u8> {
    [SIGNATURE_DOMAIN, payload].concat()
}

fn sign_payload(key: &CheckSigningKey, payload: &[u8]) -> String {
    let signature = key.0.sign(&signed_bytes(payload));
    format!(
        "{CHECK_MARKER}payload={} sig={}{MARKER_END}",
        URL_SAFE_NO_PAD.encode(payload),
        URL_SAFE_NO_PAD.encode(signature)
    )
}

/// Validates and signs a record, returning its single-line HTML comment marker.
pub fn sign_check_marker(key: &CheckSigningKey, record: &Value) -> Result<String, CheckError> {
    CheckRecord::parse(record)?;
    Ok(sign_payload(key, &canonical_bytes(record)?))
}

fn marker_fields<'a, const N: usize>(
    marker: &'a str,
    start: &str,
    names: [&str; N],
) -> Result<[&'a str; N], CheckError> {
    let malformed = CheckError::Malformed("unexpected marker fields");
    let mut fields = marker
        .strip_prefix(start)
        .and_then(|rest| rest.strip_suffix(MARKER_END))
        .ok_or(malformed.clone())?
        .split(' ');
    let mut values = [""; N];
    for (value, name) in values.iter_mut().zip(names) {
        *value = fields
            .next()
            .and_then(|field| field.strip_prefix(name)?.strip_prefix('='))
            .ok_or(malformed.clone())?;
    }
    fields.next().is_none().then_some(values).ok_or(malformed)
}

fn decode_base64(raw: &str) -> Result<Vec<u8>, CheckError> {
    URL_SAFE_NO_PAD
        .decode(raw)
        .map_err(|_| CheckError::Malformed("invalid base64url"))
}

fn decode_payload(bytes: &[u8]) -> Result<Value, CheckError> {
    let payload: Value = serde_json::from_slice(bytes)
        .map_err(|_| CheckError::Malformed("the payload is not JSON"))?;
    if canonical_bytes(&payload)? != bytes {
        return Err(CheckError::Malformed("the payload is not canonical"));
    }
    Ok(payload)
}

fn check_origin(payload: &Value, repo: &RepoSlug, anchor: u64) -> Result<(), CheckError> {
    let named = payload["repo"].as_str().unwrap_or_default();
    if !named.eq_ignore_ascii_case(repo.as_str()) {
        return Err(CheckError::WrongRepo);
    }
    if payload["issue"].as_u64() != Some(anchor) {
        return Err(CheckError::WrongAnchor);
    }
    Ok(())
}

/// Verifies one complete marker against the pinned key before reading its payload.
pub fn verify_check_marker(
    key: &CheckPublicKey,
    repo: &RepoSlug,
    anchor: u64,
    marker: &str,
) -> Result<VerifiedCheck, CheckError> {
    let [payload, signature] = marker_fields(marker, CHECK_MARKER, ["payload", "sig"])?;
    let (bytes, signature) = (decode_base64(payload)?, decode_base64(signature)?);
    UnparsedPublicKey::new(&ED25519, key.0)
        .verify(&signed_bytes(&bytes), &signature)
        .map_err(|_| CheckError::Signature)?;
    let payload = decode_payload(&bytes)?;
    let record = CheckRecord::parse(&payload)?;
    check_origin(&payload, repo, anchor)?;
    Ok(VerifiedCheck {
        record,
        payload,
        digest: sha256_hex(&bytes),
    })
}

#[derive(Deserialize)]
struct ResultRecord {
    check_id: String,
    schedule_digest: String,
    verdict: CheckVerdict,
}

fn parse_result(result: &Value) -> Result<ResultRecord, CheckError> {
    validate_check_result(result).map_err(CheckError::Invalid)?;
    ResultRecord::deserialize(result).map_err(|error| CheckError::Invalid(error.to_string()))
}

/// Validates a result for the schedule `check_id` with `digest`, and returns its verdict.
pub fn verify_check_result(
    repo: &RepoSlug,
    anchor: u64,
    (check_id, digest): (&str, &str),
    result: &Value,
) -> Result<CheckVerdict, CheckError> {
    let record = parse_result(result)?;
    check_origin(result, repo, anchor)?;
    if record.check_id != check_id || record.schedule_digest != digest {
        return Err(CheckError::WrongSchedule);
    }
    Ok(record.verdict)
}

/// Returns whether a result may record `value` as an `observed` string.
pub fn is_observed_token(value: &str) -> bool {
    value.len() <= 64 && static_regex!(r"^[a-z0-9]+(?:[._-][a-z0-9]+)*$").is_match(value)
}

fn check_evidence(spec: &Value, result: &Value) -> Result<(), CheckError> {
    let refuse = |reason: String| Err(CheckError::Invalid(reason));
    let asserted = |metric: &str| {
        let mut assertions = spec["assertions"].as_array().into_iter().flatten();
        assertions.any(|assertion| assertion["metric"] == metric)
    };
    let mut observed = result["observed"].as_object().into_iter().flatten();
    if let Some((metric, _)) = observed.find(|(name, value)| value.is_string() && !asserted(name)) {
        return refuse(format!("no assertion names the observed string {metric}"));
    }
    let Some(sample) = result.get("sample") else {
        return Ok(());
    };
    let forbidden: &[&str] = match (spec["probe"].as_str(), spec["target"]["kind"].as_str()) {
        (Some("github"), Some("check_run")) => &["deployed_sha", "deployed_at"],
        (Some("github"), _) => &["deployed_sha", "deployed_at", "run_id"],
        (Some("telemetry"), _) => &["run_id"],
        _ => return refuse("the probe takes no sample".to_owned()),
    };
    match forbidden.iter().find(|key| sample.get(key).is_some()) {
        Some(key) => refuse(format!("the probe takes no sample.{key}")),
        None => Ok(()),
    }
}

/// Validates a result like [`verify_check_result`], and its `observed` strings and `sample`
/// against the probe and assertions of `schedule`, the payload that `digest` identifies.
pub fn verify_check_result_for_schedule(
    repo: &RepoSlug,
    anchor: u64,
    bound: (&str, &str),
    schedule: &Value,
    result: &Value,
) -> Result<CheckVerdict, CheckError> {
    let verdict = verify_check_result(repo, anchor, bound, result)?;
    check_evidence(&schedule["spec"], result)?;
    Ok(verdict)
}

/// Returns the single-line HTML comment marker of a valid result.
pub fn render_result_marker(result: &Value) -> Result<String, CheckError> {
    let record = parse_result(result)?;
    let payload = URL_SAFE_NO_PAD.encode(canonical_bytes(result)?);
    let (id, digest) = (record.check_id, record.schedule_digest);
    Ok(format!(
        "{RESULT_MARKER}id={id} digest={digest} payload={payload}{MARKER_END}"
    ))
}

fn read_result_marker(marker: &str) -> Result<(ResultRecord, Value), CheckError> {
    let [id, digest, payload] = marker_fields(marker, RESULT_MARKER, ["id", "digest", "payload"])?;
    let result = decode_payload(&decode_base64(payload)?)?;
    let record = parse_result(&result)?;
    if record.check_id != id || record.schedule_digest != digest {
        return Err(CheckError::Malformed("the marker contradicts its payload"));
    }
    Ok((record, result))
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct CommentApp {
    id: NonZeroU64,
}

/// A GitHub issue comment, as its REST API returns it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct IssueComment {
    pub id: NonZeroU64,
    pub body: String,
    pub updated_at: DateTime<Utc>,
    performed_via_github_app: Option<CommentApp>,
}

impl IssueComment {
    /// The GitHub App that posted the comment, if an App did.
    pub fn app_id(&self) -> Option<u64> {
        self.performed_via_github_app
            .as_ref()
            .map(|app| app.id.get())
    }
}

/// Decodes every comment, or fails if any is malformed or repeated.
pub fn decode_issue_comments(raw: &[Value]) -> Result<Vec<IssueComment>, String> {
    let mut seen = BTreeSet::new();
    raw.iter()
        .enumerate()
        .map(|(index, value)| {
            let comment = IssueComment::deserialize(value)
                .map_err(|error| format!("malformed issue comment {index}: {error}"))?;
            if !seen.insert(comment.id) {
                return Err(format!("issue comment {} is repeated", comment.id));
            }
            Ok(comment)
        })
        .collect()
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct CheckHistory {
    /// Checks in the order of their schedule comments.
    pub checks: Vec<CheckDetail>,
    pub anomalies: Vec<CheckAnomaly>,
    /// Comments of signed cancellations whose check has no schedule, by `check_id`.
    pub unmatched_cancels: BTreeMap<String, u64>,
}

impl CheckHistory {
    pub fn check(&self, check_id: &str) -> Option<&CheckDetail> {
        self.checks
            .iter()
            .find(|check| check.summary.check_id == check_id)
    }

    fn apply_schedule(
        &mut self,
        comment_id: u64,
        verified: VerifiedCheck,
    ) -> Result<(), &'static str> {
        let CheckRecord::Schedule(schedule) = verified.record else {
            return Ok(());
        };
        if self.check(&schedule.check_id).is_some() {
            return Err("the check is already scheduled");
        }
        let cancelled = self.unmatched_cancels.remove(&schedule.check_id);
        self.checks.push(CheckDetail {
            summary: CheckSummary {
                check_id: schedule.check_id,
                state: if cancelled.is_some() {
                    CheckState::Cancelled
                } else {
                    CheckState::Scheduled
                },
                not_before: schedule.not_before,
                deadline: schedule.deadline,
                target_issue: schedule.target_issue,
                verdict: None,
            },
            schedule_digest: verified.digest,
            schedule_comment_id: comment_id,
            schedule: verified.payload,
            cancel_comment_id: cancelled,
            result_comment_id: None,
            result: None,
        });
        Ok(())
    }

    fn pending(&mut self, check_id: &str) -> Result<&mut CheckDetail, &'static str> {
        let check = self
            .checks
            .iter_mut()
            .find(|check| check.summary.check_id == check_id)
            .ok_or("the check is not scheduled")?;
        match check.summary.state {
            CheckState::Scheduled => Ok(check),
            CheckState::Cancelled => Err("the check is already cancelled"),
            CheckState::Completed => Err("the check already has a result"),
        }
    }

    fn apply_result(
        &mut self,
        (repo, anchor): (&RepoSlug, u64),
        comment_id: u64,
        check_id: &str,
        result: Value,
    ) -> Result<(), String> {
        let check = self.pending(check_id)?;
        let bound = (check_id, check.schedule_digest.as_str());
        let verdict =
            verify_check_result_for_schedule(repo, anchor, bound, &check.schedule, &result)
                .map_err(|error| error.to_string())?;
        check.summary.state = CheckState::Completed;
        check.summary.verdict = Some(verdict);
        check.result_comment_id = Some(comment_id);
        check.result = Some(result);
        Ok(())
    }
}

enum Entry {
    Signed(VerifiedCheck),
    Result(ResultRecord, Value),
}

/// Folds check comments in comment order. The first schedule of a `check_id`, and then its first
/// cancellation or accepted result, are final; every other check comment becomes an anomaly.
pub fn fold_check_history(
    repo: &RepoSlug,
    anchor: u64,
    comments: &[IssueComment],
    key: &CheckPublicKey,
    foreman_app_id: u64,
) -> CheckHistory {
    let read = |comment: &IssueComment| {
        let mut markers = comment.body.lines().map(str::trim).filter(|line| {
            line.starts_with(CHECK_MARKER.trim_end()) || line.starts_with(RESULT_MARKER.trim_end())
        });
        let marker = markers.next()?;
        Some(if markers.next().is_some() {
            Err("the comment has more than one check marker".to_owned())
        } else if marker.starts_with(RESULT_MARKER.trim_end()) {
            if comment.app_id() != Some(foreman_app_id) {
                Err("the result was not posted by the Foreman App".to_owned())
            } else {
                read_result_marker(marker)
                    .and_then(|(record, result)| {
                        check_origin(&result, repo, anchor)?;
                        Ok(Entry::Result(record, result))
                    })
                    .map_err(|error| error.to_string())
            }
        } else {
            verify_check_marker(key, repo, anchor, marker)
                .map(Entry::Signed)
                .map_err(|error| error.to_string())
        })
    };

    let mut ordered: Vec<_> = comments.iter().collect();
    ordered.sort_by_key(|comment| comment.id);
    let mut history = CheckHistory::default();
    for comment in ordered {
        let comment_id = comment.id.get();
        let Some(entry) = read(comment) else { continue };
        let (check_id, applied) = match entry {
            Err(reason) => (None, Err(reason)),
            Ok(Entry::Result(record, result)) => {
                let origin = (repo, anchor);
                let applied = history.apply_result(origin, comment_id, &record.check_id, result);
                (Some(record.check_id), applied)
            }
            Ok(Entry::Signed(verified)) => {
                let check_id = verified.record.check_id().to_owned();
                let applied = if matches!(verified.record, CheckRecord::Schedule(_)) {
                    history.apply_schedule(comment_id, verified)
                } else if history.check(&check_id).is_none() {
                    let cancels = &mut history.unmatched_cancels;
                    cancels.entry(check_id.clone()).or_insert(comment_id);
                    Ok(())
                } else {
                    history.pending(&check_id).map(|check| {
                        check.summary.state = CheckState::Cancelled;
                        check.cancel_comment_id = Some(comment_id);
                    })
                };
                (Some(check_id), applied.map_err(str::to_owned))
            }
        };
        if let Err(reason) = applied {
            history.anomalies.push(CheckAnomaly {
                comment_id,
                check_id,
                reason,
            });
        }
    }
    for (check_id, comment_id) in &history.unmatched_cancels {
        history.anomalies.push(CheckAnomaly {
            comment_id: *comment_id,
            check_id: Some(check_id.clone()),
            reason: "the cancelled check is not scheduled".to_owned(),
        });
    }
    history
}

#[cfg(test)]
mod tests;
