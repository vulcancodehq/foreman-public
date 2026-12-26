//! Founder alerts. A message holds only fields of fixed shape, never text from a model, an issue, a
//! log or a URL.

use std::time::Duration;

use reqwest::redirect::Policy;
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::config::TelegramConfig;
use crate::error::{CoordError, CoordResult};
use crate::scope::CaseId;

pub const TELEGRAM: &str = "telegram";
const SEND_TIMEOUT: Duration = Duration::from_secs(20);
const SHORT_SHA: usize = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, strum::IntoStaticStr)]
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
}

/// One alert. `source_id` and `occurrence` identify it, so it is sent at most once.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Alert {
    #[serde(skip)]
    pub source_id: String,
    #[serde(skip)]
    pub occurrence: String,
    pub status: AlertStatus,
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
            case_id: None,
            issue: None,
            pr: None,
            head_sha: None,
        }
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
    pub fn case(mut self, case: &CaseId) -> Self {
        self.case_id = Some(case.as_str().to_owned());
        self
    }

    /// Formats the message. A field that does not have its fixed shape is left out.
    pub fn render(&self) -> CoordResult<String> {
        let mut parts = vec![format!("foreman {}", <&str>::from(self.status))];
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

/// Accepts only the exact grammar of a message, so nothing else can leave the host.
pub fn is_scrubbed(text: &str) -> bool {
    let mut lines = text.split('\n');
    let status = lines.next().and_then(|line| line.strip_prefix("foreman "));
    let known =
        status.is_some_and(|status| serde_json::from_value::<AlertStatus>(json!(status)).is_ok());
    known
        && lines.all(|line| match line.split_once(' ') {
            Some(("case", id)) => CaseId::parse(id).is_some(),
            Some(("issue" | "pr", number)) => is_number(number),
            Some(("commit", sha)) => (7..=SHORT_SHA).contains(&sha.len()) && is_lower_hex(sha),
            _ => false,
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

pub struct TelegramSender {
    http: reqwest::Client,
    api_url: String,
    token: SecretString,
    chat_id: i64,
}

impl TelegramSender {
    pub fn new(api_url: &str, token: SecretString, chat_id: i64) -> CoordResult<Self> {
        let http = reqwest::Client::builder()
            .timeout(SEND_TIMEOUT)
            .redirect(Policy::none())
            .build()
            .map_err(|error| CoordError::Config(error.without_url().to_string()))?;
        Ok(Self {
            http,
            api_url: api_url.trim_end_matches('/').to_owned(),
            token,
            chat_id,
        })
    }

    pub fn from_config(config: &TelegramConfig) -> CoordResult<Self> {
        Self::new(&config.api_url, config.read_token()?, config.chat_id)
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
    fn the_scrubber_refuses_everything_outside_the_grammar() {
        for text in [
            "foreman ready_for_founder\nsee https://example.com",
            "foreman unknown_status",
            "foreman needs_decision\ncase http://x",
            "foreman needs_decision\nissue 12 because it failed",
            "foreman needs_decision\ncommit 0123",
            "foreman needs_decision\n",
            "hello",
        ] {
            assert!(!is_scrubbed(text), "{text:?}");
        }
    }
}
