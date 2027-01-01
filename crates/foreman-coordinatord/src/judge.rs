//! Model jobs. Each one runs read-only as the judge account and answers with JSON.

mod sudo;

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use foreman_protocol::is_sha256_hex;
use foreman_runtime::ProcessIdentity;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

pub use sudo::{Expiry, SudoJudge};

use crate::config::JudgeOverride;

/// Longest draft that is accepted. GitHub refuses an issue body above 65536 characters.
pub const MAX_DRAFT_BYTES: usize = 48 * 1024;
const MAX_FINDINGS: usize = 40;
const MAX_FINDING_BYTES: usize = 4 * 1024;
const MAX_TOUCHES: usize = 400;

const DRAFTER_PROMPT: &str = include_str!("prompts/drafter.md");
const VERIFIER_PROMPT: &str = include_str!("prompts/verifier.md");
const VERIFIER_FOLLOWUP_PROMPT: &str = include_str!("prompts/verifier_followup.md");
const WAKE_PROMPT: &str = include_str!("prompts/wake.md");
const OBSERVATION_PROMPT: &str = include_str!("prompts/observation_judge.md");

const DRAFTER_SCHEMA: &str = r#"{"type":"object","additionalProperties":false,"required":["draft_markdown"],"properties":{"draft_markdown":{"type":"string"}}}"#;
const VERIFIER_SCHEMA: &str = r#"{"type":"object","additionalProperties":false,"required":["verdict","findings","touches","founder_questions","investigation_questions","questions"],"properties":{"verdict":{"type":"string","enum":["pass","revise"]},"findings":{"type":"array","items":{"type":"object","additionalProperties":false,"required":["quote","evidence","correction"],"properties":{"quote":{"type":"string"},"evidence":{"type":"string"},"correction":{"type":"string"}}}},"touches":{"type":"array","items":{"type":"string"}},"founder_questions":{"type":"boolean"},"investigation_questions":{"type":"boolean"},"questions":{"type":"array","items":{"type":"string"}}}}"#;
const WAKE_SCHEMA: &str = r#"{"type":"object","additionalProperties":false,"required":["action","reason_code"],"properties":{"action":{"type":"string","enum":["resume","escalate","wait"]},"reason_code":{"type":"string","enum":["fixable_in_scope","needs_founder","scope_change","repeated_failure","already_handled","unclear"]}}}"#;
const OBSERVATION_SCHEMA: &str = r#"{"type":"object","additionalProperties":false,"required":["verdict","reason_code"],"properties":{"verdict":{"type":"string","enum":["pass","fail","inconclusive"]},"reason_code":{"type":"string","enum":["consistent","regression","insufficient_evidence","unclear"]}}}"#;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug, Error)]
pub enum JudgeError {
    #[error("the judge was stopped")]
    Stopped,
    #[error("the judge timed out")]
    TimedOut,
    /// Its processes may still read the checkout, so no other judge may start.
    #[error("the judge may still run: {0}")]
    StillRunning(String),
    #[error("the judge could not run: {0}")]
    Unavailable(String),
    /// The backend refused to continue the requested session.
    #[error("the judge could not resume its session: {0}")]
    ResumeFailed(String),
    #[error("the judge gave an unusable answer: {0}")]
    InvalidAnswer(String),
}

impl JudgeError {
    /// What went wrong if the job ended and another one may start.
    pub(crate) const fn fault(&self) -> Option<JudgeFault> {
        match self {
            Self::TimedOut => Some(JudgeFault::TimedOut),
            Self::Unavailable(_) | Self::ResumeFailed(_) => Some(JudgeFault::Unavailable),
            Self::InvalidAnswer(_) => Some(JudgeFault::InvalidAnswer),
            Self::Stopped | Self::StillRunning(_) => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, strum::IntoStaticStr)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub(crate) enum JudgeFault {
    TimedOut,
    Unavailable,
    InvalidAnswer,
}

/// The configuration that names the model of a job. Both run as the same account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
pub enum JudgeProfile {
    Primary,
    Fallback,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JudgeRole {
    Drafter,
    Verifier,
    Wake,
    ObservationJudge,
}

impl JudgeRole {
    pub const fn schema(self) -> &'static str {
        match self {
            Self::Drafter => DRAFTER_SCHEMA,
            Self::Verifier => VERIFIER_SCHEMA,
            Self::Wake => WAKE_SCHEMA,
            Self::ObservationJudge => OBSERVATION_SCHEMA,
        }
    }

    const fn instructions(self) -> &'static str {
        match self {
            Self::Drafter => DRAFTER_PROMPT,
            Self::Verifier => VERIFIER_PROMPT,
            Self::Wake => WAKE_PROMPT,
            Self::ObservationJudge => OBSERVATION_PROMPT,
        }
    }
}

/// Receives the process of a job before its model can answer.
pub type OnSpawn = Arc<dyn Fn(ProcessIdentity) -> BoxFuture<'static, ()> + Send + Sync>;

pub struct JudgeRequest {
    pub role: JudgeRole,
    pub profile: JudgeProfile,
    pub context: Value,
    /// Commit that the read-only checkout must hold.
    pub commit: String,
    /// The backend session to continue. A verifier then gets the instructions for a follow-up.
    pub resume_session_id: Option<String>,
    pub on_spawn: OnSpawn,
}

impl JudgeRequest {
    pub fn prompt(&self) -> String {
        let instructions = match (self.role, &self.resume_session_id) {
            (JudgeRole::Verifier, Some(_)) => VERIFIER_FOLLOWUP_PROMPT,
            (role, _) => role.instructions(),
        };
        let rubric = self.legacy_perf_rubric();
        let rubric = rubric.map_or_else(String::new, |text| format!("\n{text}\n"));
        format!("{instructions}{rubric}\n# Context\n\n{}\n", self.context)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JudgeOutput {
    pub value: Value,
    /// The session that answered, as the backend reports it.
    pub session_id: Option<String>,
}

pub trait JudgeRunner: Send + Sync {
    /// The model that jobs of `profile` run, if one is configured.
    fn model_choice(&self, profile: JudgeProfile) -> Option<JudgeOverride>;

    /// Runs one job in at most one model process, also if its session cannot be resumed. `source` is
    /// a local repository that contains the commit. Any error except [`JudgeError::StillRunning`]
    /// means that no process of the job is left.
    fn run(
        &self,
        request: JudgeRequest,
        source: PathBuf,
    ) -> BoxFuture<'_, Result<JudgeOutput, JudgeError>>;

    /// Kills the running job and its process group, and refuses new jobs from then on.
    fn stop(&self) -> BoxFuture<'_, Result<(), JudgeError>>;

    /// Kills the process group that an earlier daemon left behind, if it still runs.
    fn kill_leftover(&self, process: ProcessIdentity) -> BoxFuture<'_, Result<(), JudgeError>>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Pass,
    Revise,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct Finding {
    pub quote: String,
    pub evidence: String,
    pub correction: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Verification {
    pub verdict: Verdict,
    pub findings: Vec<Finding>,
    pub touches: Vec<String>,
    /// Only the founder can settle one of the questions.
    pub founder_questions: bool,
    /// The repository can settle one of the questions.
    pub investigation_questions: bool,
    pub questions: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WakeAction {
    Resume,
    Escalate,
    Wait,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WakeReason {
    FixableInScope,
    NeedsFounder,
    ScopeChange,
    RepeatedFailure,
    AlreadyHandled,
    Unclear,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WakeDecision {
    pub action: WakeAction,
    pub reason_code: WakeReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservationVerdict {
    Pass,
    Fail,
    Inconclusive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservationReason {
    Consistent,
    Regression,
    InsufficientEvidence,
    Unclear,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservationDecision {
    pub verdict: ObservationVerdict,
    pub reason_code: ObservationReason,
}

fn answer<T: DeserializeOwned>(value: Value) -> Result<T, JudgeError> {
    serde_json::from_value(value).map_err(|error| JudgeError::InvalidAnswer(error.to_string()))
}

fn invalid<T>(reason: &str) -> Result<T, JudgeError> {
    Err(JudgeError::InvalidAnswer(reason.to_owned()))
}

pub fn parse_draft(value: Value) -> Result<String, JudgeError> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Answer {
        draft_markdown: String,
    }
    let draft = answer::<Answer>(value)?.draft_markdown;
    let control = |c: char| c.is_control() && !matches!(c, '\n' | '\t');
    if draft.trim().is_empty() || draft.len() > MAX_DRAFT_BYTES || draft.contains(control) {
        return invalid("the draft is empty, oversized or holds control characters");
    }
    Ok(draft)
}

pub fn parse_verification(value: Value) -> Result<Verification, JudgeError> {
    let verification: Verification = answer(value)?;
    let oversized = |finding: &Finding| {
        [&finding.quote, &finding.evidence, &finding.correction]
            .iter()
            .any(|text| text.len() > MAX_FINDING_BYTES)
    };
    if verification.findings.len() > MAX_FINDINGS
        || verification.touches.len() > MAX_TOUCHES
        || verification.findings.iter().any(oversized)
        || verification.questions.len() > MAX_FINDINGS
        || verification
            .questions
            .iter()
            .any(|question| question.len() > MAX_FINDING_BYTES)
    {
        return invalid("the verification is oversized");
    }
    if (verification.verdict == Verdict::Pass) != verification.findings.is_empty() {
        return invalid("the verdict contradicts the findings");
    }
    let has_questions = !verification.questions.is_empty();
    let flagged = verification.founder_questions || verification.investigation_questions;
    if verification.questions.iter().any(|q| q.trim().is_empty())
        || (has_questions && !flagged)
        || (verification.investigation_questions && !has_questions)
    {
        return invalid("the question flags contradict the questions");
    }
    Ok(verification)
}

pub fn parse_wake(value: Value) -> Result<WakeDecision, JudgeError> {
    let decision: WakeDecision = answer(value)?;
    if decision.action == WakeAction::Resume && decision.reason_code != WakeReason::FixableInScope {
        return invalid("a resume needs a cause that is fixable in scope");
    }
    Ok(decision)
}

pub fn parse_observation(value: Value) -> Result<ObservationDecision, JudgeError> {
    use ObservationReason::{Consistent, InsufficientEvidence, Regression, Unclear};
    let decision: ObservationDecision = answer(value)?;
    let agrees = match decision.verdict {
        ObservationVerdict::Pass => decision.reason_code == Consistent,
        ObservationVerdict::Fail => decision.reason_code == Regression,
        ObservationVerdict::Inconclusive => {
            matches!(decision.reason_code, InsufficientEvidence | Unclear)
        }
    };
    if agrees {
        Ok(decision)
    } else {
        invalid("the verdict contradicts its reason")
    }
}

/// Whether `draft` still has the digest that was taken before its verification.
pub fn is_unchanged(draft: &str, sha256: &str) -> bool {
    is_sha256_hex(sha256) && foreman_contract::sha256::sha256_hex(draft.as_bytes()) == sha256
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_legacy_cycle_adds_its_benchmark_rubric_except_to_a_resumed_session() {
        use JudgeRole::{Drafter, Verifier};
        for (role, session, has_rubric) in [
            (Drafter, None, true),
            (Verifier, None, true),
            (Verifier, Some("s".to_owned()), false),
        ] {
            let request = JudgeRequest {
                role,
                profile: JudgeProfile::Primary,
                context: json!({"perf_cycle": {}}),
                commit: String::new(),
                resume_session_id: session,
                on_spawn: Arc::new(|_| Box::pin(async {})),
            };
            let is_added = request.prompt().contains("a benchmark found");
            assert_eq!(is_added, has_rubric, "{role:?}");
        }
    }

    #[test]
    fn malformed_oversized_or_contradictory_answers_are_refused() {
        let finding = json!({"quote": "q", "evidence": "e", "correction": "c"});
        for value in [
            json!({}),
            json!({"draft_markdown": " "}),
            json!({"draft_markdown": "a\u{0}b"}),
            json!({"draft_markdown": "x".repeat(MAX_DRAFT_BYTES + 1)}),
            json!({"draft_markdown": "x", "extra": 1}),
        ] {
            assert!(parse_draft(value).is_err());
        }
        for (verdict, findings) in [
            ("pass", json!([finding])),
            ("revise", json!([])),
            ("approve", json!([])),
        ] {
            let value = json!({"verdict": verdict, "findings": findings, "touches": [], "founder_questions": false, "investigation_questions": false, "questions": []});
            assert!(parse_verification(value).is_err(), "{verdict}");
        }
        let oversized = "x".repeat(MAX_FINDING_BYTES + 1);
        for (founder, investigation, questions, valid) in [
            (false, false, json!([]), true),
            (false, true, json!(["q"]), true),
            (true, true, json!(["q"]), true),
            (true, false, json!([]), true),
            (false, true, json!([]), false),
            (false, true, json!([" "]), false),
            (false, false, json!(["q"]), false),
            (false, true, json!([oversized]), false),
            (false, true, json!(vec!["q"; MAX_FINDINGS + 1]), false),
        ] {
            let value = json!({"verdict": "pass", "findings": [], "touches": [], "founder_questions": founder, "investigation_questions": investigation, "questions": questions});
            assert_eq!(
                parse_verification(value).is_ok(),
                valid,
                "{founder} {investigation}"
            );
        }
        for (action, reason_code, valid) in [
            ("resume", "fixable_in_scope", true),
            ("resume", "unclear", false),
            ("escalate", "scope_change", true),
            ("merge", "unclear", false),
        ] {
            let value = json!({"action": action, "reason_code": reason_code});
            assert_eq!(parse_wake(value).is_ok(), valid, "{action} {reason_code}");
        }
        for (verdict, reason_code, valid) in [
            ("pass", "consistent", true),
            ("pass", "unclear", false),
            ("fail", "regression", true),
            ("fail", "insufficient_evidence", false),
            ("inconclusive", "insufficient_evidence", true),
            ("inconclusive", "unclear", true),
            ("inconclusive", "consistent", false),
            ("expired", "unclear", false),
        ] {
            let value = json!({"verdict": verdict, "reason_code": reason_code});
            let parsed = parse_observation(value);
            assert_eq!(parsed.is_ok(), valid, "{verdict} {reason_code}");
        }
    }
}
