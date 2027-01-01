//! Founder alerts. A message holds only fields of fixed shape, never text from a model, an issue, a
//! log or a URL.

use std::time::Duration;

use reqwest::redirect::Policy;
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::config::{CoordinatorConfig, TelegramConfig};
use crate::error::{CoordError, CoordResult};
use crate::scope::CaseId;

pub const TELEGRAM: &str = "telegram";
const SEND_TIMEOUT: Duration = Duration::from_secs(20);
const SHORT_SHA: usize = 12;

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, strum::IntoStaticStr,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum AlertStatus {
    ReadyForFounder,
    NeedsDecision,
    BudgetExhausted,
    CircuitBreaker,
    PreArmedPrHalted,
    EmergencyStop,
    UiQaRequired,
    CheckPassed,
    CheckFailedFiled,
    CheckNeedsFounder,
    CheckReminder,
    CheckExpired,
    CheckInconclusive,
}

/// Why an alert was raised. Only these words can follow `reason` in a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, strum::IntoStaticStr)]
#[cfg_attr(test, derive(strum::VariantArray))]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum AlertReason {
    FounderQuestions,
    InvestigationQuestions,
    GatedTouches,
    PreviewRefused,
    LintRepairsExhausted,
    RevisionsExhausted,
    WakesExhausted,
    DailyWakesExhausted,
    CorruptWork,
    JudgeRetriesExhausted,
    ApplyRefused,
    EpisodeInactive,
    OutsideGoal,
    LaneBlockMissing,
    RouteConflict,
    ExtraCheckFailed,
    ExtraCheckPendingTimeout,
    ExtraCheckStaleBase,
    ExtraCheckCyclesExhausted,
    ReviewRoundsExhausted,
    LaneNoPullRequest,
    LaneStalled,
    LaneWallExceeded,
    LaneAttemptsExhausted,
    JudgeEscalate,
    JudgeFault,
    JudgeStillRunning,
    ResumeRefused,
    HandoffBroken,
    HandoffHeld,
    PrOnlyPolicy,
    ArmedPr,
    CheckFailed,
    CheckAnchorUnavailable,
    CheckReadFailed,
    CheckUnverified,
    CheckDeliveryRefused,
    CheckDeliveryUncertain,
    CheckFilingRefused,
    CheckFilingUncertain,
}

/// One alert. `source_id` and `occurrence` identify it, so it is sent at most once.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Alert {
    #[serde(skip)]
    pub source_id: String,
    #[serde(skip)]
    pub occurrence: String,
    pub status: AlertStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<AlertReason>,
    #[serde(default)]
    pub case_id: Option<String>,
    #[serde(default)]
    pub issue: Option<u64>,
    #[serde(default)]
    pub pr: Option<u64>,
    #[serde(default)]
    pub head_sha: Option<String>,
}

impl Alert {
    pub fn new(
        status: AlertStatus,
        source_id: impl Into<String>,
        occurrence: impl Into<String>,
    ) -> Self {
        Self {
            source_id: source_id.into(),
            occurrence: occurrence.into(),
            status,
            reason: None,
            case_id: None,
            issue: None,
            pr: None,
            head_sha: None,
        }
    }

    /// An alert about one scheduled check. The message does not name the check.
    pub(crate) fn check(status: AlertStatus, check_id: &str, occurrence: &str) -> Self {
        Self::new(status, format!("check:{check_id}"), occurrence)
    }

    /// The summary of a check may be on its target issue, so it is not posted again.
    pub(crate) fn uncertain_summary(check_id: &str) -> Self {
        Self::check(
            AlertStatus::CheckNeedsFounder,
            check_id,
            "summary-uncertain",
        )
        .reason(AlertReason::CheckDeliveryUncertain)
    }

    #[must_use]
    pub fn reason(mut self, reason: AlertReason) -> Self {
        self.reason = Some(reason);
        self
    }

    #[must_use]
    pub fn issue(mut self, issue: u64) -> Self {
        self.issue = Some(issue);
        self
    }

    #[must_use]
    pub fn pull(mut self, pr: u64, head_sha: &str) -> Self {
        self.pr = Some(pr);
        self.head_sha = Some(head_sha.to_owned());
        self
    }

    #[must_use]
    pub fn commit(mut self, head_sha: Option<String>) -> Self {
        self.head_sha = head_sha;
        self
    }

    #[must_use]
    pub fn case(mut self, case: &CaseId) -> Self {
        self.case_id = Some(case.as_str().to_owned());
        self
    }

    /// Formats the message. A field that does not have its fixed shape is left out.
    pub fn render(&self) -> CoordResult<String> {
        let mut parts = vec![format!("foreman {}", <&str>::from(self.status))];
        let reason = self.reason.map(<&str>::from);
        parts.extend(reason.map(|reason| format!("reason {reason}")));
        let case = self.case_id.as_deref().and_then(CaseId::parse);
        parts.extend(case.map(|case| format!("case {}", case.as_str())));
        parts.extend(self.issue.map(|issue| format!("issue {issue}")));
        parts.extend(self.pr.map(|pr| format!("pr {pr}")));
        let commit = self.head_sha.as_deref().and_then(short_sha);
        parts.extend(commit.map(|sha| format!("commit {sha}")));
        let text = parts.join("\n");
        if is_scrubbed(&text) {
            Ok(text)
        } else {
            Err(CoordError::answer(
                "notifier",
                "the message is not fixed-field",
            ))
        }
    }
}

fn short_sha(sha: &str) -> Option<&str> {
    sha.get(..SHORT_SHA).filter(|short| is_lower_hex(short))
}

fn is_lower_hex(text: &str) -> bool {
    text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_number(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

/// Accepts only the exact grammar of a message, with each field at most once and in order, so nothing else can leave the host.
pub fn is_scrubbed(text: &str) -> bool {
    const FIELDS: [&str; 5] = ["reason", "case", "issue", "pr", "commit"];
    let mut lines = text.split('\n');
    let mut left = FIELDS.iter();
    let status = lines.next().and_then(|line| line.strip_prefix("foreman "));
    let known =
        status.is_some_and(|status| serde_json::from_value::<AlertStatus>(json!(status)).is_ok());
    known
        && lines.all(|line| {
            let (field, value) = line.split_once(' ').unwrap_or_default();
            left.any(|next| *next == field)
                && match field {
                    "reason" => serde_json::from_value::<AlertReason>(json!(value)).is_ok(),
                    "case" => CaseId::parse(value).is_some(),
                    "commit" => (7..=SHORT_SHA).contains(&value.len()) && is_lower_hex(value),
                    _ => is_number(value),
                }
        })
}

/// What is known about one attempt to send.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    Delivered,
    /// The message certainly did not arrive, so it may be sent again.
    Refused,
    /// The message may have arrived, so it is never sent again.
    Uncertain,
}

/// Where alerts go.
pub enum Notifier {
    None,
    Telegram(TelegramSender),
}

impl Notifier {
    pub fn from_config(config: &CoordinatorConfig) -> CoordResult<Self> {
        config.telegram_sink().map_or(Ok(Self::None), |telegram| {
            let sender = TelegramSender::new(telegram, telegram.read_token()?)?;
            Ok(Self::Telegram(sender))
        })
    }
}

pub struct TelegramSender {
    http: reqwest::Client,
    api_url: String,
    token: SecretString,
    chat_id: i64,
}

impl TelegramSender {
    pub fn new(config: &TelegramConfig, token: SecretString) -> CoordResult<Self> {
        let http = reqwest::Client::builder()
            .timeout(SEND_TIMEOUT)
            .redirect(Policy::none())
            .build()
            .map_err(|error| CoordError::Config(error.without_url().to_string()))?;
        Ok(Self {
            http,
            api_url: config.api_url.trim_end_matches('/').to_owned(),
            token,
            chat_id: config.chat_id,
        })
    }

    pub async fn send(&self, text: &str) -> Delivery {
        let url = format!(
            "{}/bot{}/sendMessage",
            self.api_url,
            self.token.expose_secret()
        );
        let body = json!({ "chat_id": self.chat_id, "text": text });
        match self.http.post(url).json(&body).send().await {
            Ok(response) if response.status().is_success() => Delivery::Delivered,
            Ok(response) if response.status().is_client_error() => Delivery::Refused,
            Ok(_) => Delivery::Uncertain,
            Err(error) if error.is_connect() || error.is_builder() => Delivery::Refused,
            Err(_) => Delivery::Uncertain,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_holds_only_fixed_fields() {
        let sha = "0123456789abcdef0123456789abcdef01234567";
        let mut alert = Alert::new(AlertStatus::ReadyForFounder, "s", "o")
            .issue(3576)
            .pull(12, sha)
            .case(&CaseId::parse("explore_apps_signal_growth").unwrap());
        assert_eq!(
            alert.render().unwrap(),
            "foreman ready_for_founder\ncase explore_apps_signal_growth\nissue 3576\npr 12\ncommit 0123456789ab"
        );
        for hostile in [
            "https://evil.example/x",
            "select * from apps",
            "Case",
            "a\nissue 1",
            "",
        ] {
            alert.case_id = Some(hostile.to_owned());
            alert.head_sha = Some(hostile.to_owned());
            assert_eq!(
                alert.render().unwrap(),
                "foreman ready_for_founder\nissue 3576\npr 12",
                "{hostile:?}"
            );
        }
    }

    #[test]
    fn every_reason_passes_the_scrubber_and_an_alert_without_one_is_readable() {
        use strum::VariantArray as _;
        for reason in AlertReason::VARIANTS {
            let alert = Alert::new(AlertStatus::NeedsDecision, "s", "o").reason(*reason);
            let word = <&str>::from(reason);
            let text = alert.render().unwrap();
            assert_eq!(text, format!("foreman needs_decision\nreason {word}"));
            assert_eq!(json!(alert)["reason"], word);
        }
        let legacy =
            r#"{"status":"needs_decision","case_id":null,"issue":1,"pr":null,"head_sha":null}"#;
        let alert: Alert = serde_json::from_str(legacy).unwrap();
        assert_eq!((alert.reason, alert.issue), (None, Some(1)));
        assert!(!json!(alert).to_string().contains("reason"));
    }

    #[test]
    fn the_scrubber_refuses_everything_outside_the_grammar() {
        for text in [
            "foreman ready_for_founder\nsee https://example.com",
            "foreman unknown_status",
            "foreman needs_decision\ncase http://x",
            "foreman needs_decision\nissue 12 because it failed",
            "foreman needs_decision\ncommit 0123",
            "foreman needs_decision\n",
            "foreman needs_decision\nreason because_it_failed",
            "foreman needs_decision\nreason founder_questions\nreason gated_touches",
            "foreman needs_decision\nreason gated_touches\nreason gated_touches",
            "foreman needs_decision\nissue 1\nreason gated_touches",
            "foreman needs_decision\ncase a_b\ncase c_d",
            "foreman needs_decision\nissue 1\nissue 2",
            "foreman needs_decision\npr 1\npr 2",
            "foreman needs_decision\ncommit 0123456\ncommit 0123456",
            "foreman needs_decision\nreason Founder_Questions",
            "foreman needs_decision\nreason founder questions",
            "foreman needs_decision\nreason founder_questions.",
            "foreman needs_decision\nreason founder_questions which limit?",
            "foreman needs_decision\nreason  founder_questions",
            "foreman needs_decision\nreason ",
            "foreman needs_decision\nreason",
            "hello",
        ] {
            assert!(!is_scrubbed(text), "{text:?}");
        }
    }
}
