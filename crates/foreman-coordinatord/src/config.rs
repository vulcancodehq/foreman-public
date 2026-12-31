use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use foreman_host_config::models::validate_harness_model_effort;
use foreman_ipc::{TrustedFilePolicy, current_euid, read_trusted_bytes, resolve_username_uid};
use foreman_protocol::{BROKER_SOCKET, HarnessKind, REVIEWER_SOCKET, RepoSlug};
use foreman_runtime::validate_posix_username;
use secrecy::SecretString;
use serde::Deserialize;
use url::Url;

use crate::error::{CoordError, CoordResult};
use crate::notify::AlertStatus;

fn default_route() -> String {
    "default".to_owned()
}

fn default_reviewer_socket() -> PathBuf {
    REVIEWER_SOCKET.into()
}

fn default_broker_socket() -> PathBuf {
    BROKER_SOCKET.into()
}

fn default_github_api() -> String {
    foreman_github::DEFAULT_API_BASE_URL.to_owned()
}

fn default_telegram_api() -> String {
    "https://api.telegram.org".to_owned()
}

fn default_migration_paths() -> Vec<String> {
    ["**/migrations/**", "**/migration/**", "**/*.sql"]
        .map(str::to_owned)
        .to_vec()
}

const fn default_heartbeat_secs() -> u64 {
    60
}

const fn default_max_lint_repairs() -> u32 {
    2
}

const MAX_LINT_REPAIRS: u32 = 4;

const fn default_max_refine_rounds() -> u32 {
    2
}

pub(crate) const MAX_REFINE_ROUNDS: u32 = 4;

pub(crate) const PAIR_REVIEW: &str = "Pair review";

const MAX_PENDING_TIMEOUT_SECS: u64 = 86_400;

const fn default_max_cycles() -> u32 {
    3
}

const MAX_CYCLES: u32 = 4;

/// `coordinatord.yml`. Unknown keys are refused.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CoordinatorConfig {
    pub repo: String,
    pub goal_path: PathBuf,
    /// Private directory of the database, the interlock, the control socket and `health.json`.
    pub state_dir: PathBuf,
    pub foremand_socket: PathBuf,
    #[serde(default = "default_reviewer_socket")]
    pub reviewer_socket: PathBuf,
    #[serde(default = "default_broker_socket")]
    pub broker_socket: PathBuf,
    /// The GitHub App whose `Pair review` check counts.
    pub reviewer_app_id: u64,
    #[serde(default = "default_route")]
    pub route: String,
    #[serde(default = "default_github_api")]
    pub github_api_url: String,
    /// Globs of files that change a schema. A pull request that touches one goes to the founder.
    #[serde(default = "default_migration_paths")]
    pub migration_paths: Vec<String>,
    /// Opt-in protective labels for PR-only armed-PR alerts and admission halts. Empty (default)
    /// protects every armed open pull request in the repository.
    #[serde(default)]
    pub pr_only_protect_labels: Vec<String>,
    /// Check runs, each pinned to its GitHub App, that must pass before a handoff. One that fails,
    /// is skipped or stays pending too long goes to the founder.
    #[serde(default)]
    pub extra_required_checks: Vec<ExtraRequiredCheck>,
    /// Longest time between two checks without an event.
    #[serde(default = "default_heartbeat_secs")]
    pub heartbeat_secs: u64,
    pub judge: JudgeConfig,
    /// Model that takes over a refinement that `judge` could not finish. It runs as `judge.user`.
    #[serde(default)]
    pub fallback_judge: Option<JudgeOverride>,
    pub budgets: Budgets,
    /// Where alerts go. Without it and `telegram`, they are only recorded.
    #[serde(default)]
    pub notifier: Option<NotifierConfig>,
    /// Alias of a `notifier` of the kind `telegram`. Only one of the two may be set.
    #[serde(default)]
    pub telegram: Option<TelegramConfig>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum NotifierConfig {
    None {},
    Telegram(TelegramConfig),
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtraRequiredCheck {
    pub name: String,
    pub app_id: u64,
    pub pending_timeout_secs: u64,
    /// Lets the lane answer a failed performance proof of this check instead of the founder. At
    /// most one check may set it.
    #[serde(default)]
    pub perf_cycles: Option<PerfCycleConfig>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PerfCycleConfig {
    /// Implementations of one pull request, with the first one.
    #[serde(default = "default_max_cycles")]
    pub max_cycles: u32,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JudgeConfig {
    /// Account that runs every model process. It may not be the account of this daemon.
    pub user: String,
    pub home: PathBuf,
    pub harness: HarnessKind,
    pub model: String,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub command: Option<PathBuf>,
    /// Directory that this daemon owns and the judge can only read. It holds the pinned checkout.
    pub exchange_dir: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JudgeOverride {
    pub harness: HarnessKind,
    pub model: String,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub command: Option<PathBuf>,
}

/// Hard caps. Each one counts independently of the others.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Budgets {
    pub max_daily_wakes: u32,
    pub max_wakes_per_issue: u32,
    pub max_lane_attempts_per_issue: u32,
    /// Reviews and discussions of one pull request, reserved with its lane.
    pub max_review_rounds: u32,
    pub wake_timeout_secs: u64,
    pub max_lane_wall_secs: u64,
    /// Extra drafts of one issue revision that only correct mechanical refusals. Zero allows none.
    #[serde(default = "default_max_lint_repairs")]
    pub max_lint_repairs: u32,
    /// Drafts of one refinement that answer findings or questions, with the first draft.
    #[serde(default = "default_max_refine_rounds")]
    pub max_refine_rounds: u32,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TelegramConfig {
    pub token_file: PathBuf,
    pub chat_id: i64,
    #[serde(default = "default_telegram_api")]
    pub api_url: String,
    /// The only statuses that are sent. Every status is sent without it.
    #[serde(default)]
    pub alert_filter: Option<BTreeSet<AlertStatus>>,
}

pub(crate) fn read_private(path: &Path) -> CoordResult<Vec<u8>> {
    let policy = TrustedFilePolicy::private_user(current_euid());
    read_trusted_bytes(path, &policy)
        .map_err(|error| CoordError::Config(error.to_string()))?
        .ok_or_else(|| CoordError::Config(format!("{} is missing", path.display())))
}

impl TelegramConfig {
    fn validate(&self) -> CoordResult<()> {
        if !self.token_file.is_absolute() {
            return Err(CoordError::Config(
                "telegram.token_file must be an absolute path".into(),
            ));
        }
        require_http(&self.api_url).map(drop)
    }

    pub fn read_token(&self) -> CoordResult<SecretString> {
        let policy = TrustedFilePolicy::private_secret(current_euid());
        let bytes = read_trusted_bytes(&self.token_file, &policy)
            .map_err(|error| CoordError::Config(error.to_string()))?
            .ok_or_else(|| CoordError::Config("the Telegram token file is missing".into()))?;
        let token = String::from_utf8(bytes)
            .map_err(|_| CoordError::Config("the Telegram token is not UTF-8".into()))?;
        let token = token.trim();
        let valid = !token.is_empty()
            && token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'_' | b'-'));
        if !valid {
            return Err(CoordError::Config("the Telegram token is malformed".into()));
        }
        Ok(token.to_owned().into())
    }
}

impl CoordinatorConfig {
    pub fn load(path: &Path) -> CoordResult<Self> {
        let config: Self = serde_yaml_ng::from_slice(&read_private(path)?)
            .map_err(|error| CoordError::Config(format!("{}: {error}", path.display())))?;
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> CoordResult<()> {
        let refuse = |reason: String| Err(CoordError::Config(reason));
        let slug =
            RepoSlug::parse(&self.repo).map_err(|error| CoordError::Config(error.to_string()))?;
        if slug.canonical_key() != self.repo {
            return refuse(format!(
                "repo must be lowercase owner/name, not {}",
                self.repo
            ));
        }
        for (key, path) in [
            ("goal_path", &self.goal_path),
            ("state_dir", &self.state_dir),
            ("foremand_socket", &self.foremand_socket),
            ("reviewer_socket", &self.reviewer_socket),
            ("broker_socket", &self.broker_socket),
            ("judge.home", &self.judge.home),
            ("judge.exchange_dir", &self.judge.exchange_dir),
        ] {
            if !path.is_absolute() {
                return refuse(format!("{key} must be an absolute path"));
            }
        }
        if self.judge.exchange_dir.starts_with(&self.state_dir) {
            return refuse("judge.exchange_dir must be outside the private state_dir".into());
        }
        if self.reviewer_app_id == 0 || self.heartbeat_secs == 0 || self.heartbeat_secs > 3_600 {
            return refuse("reviewer_app_id and heartbeat_secs (1..=3600) must be set".into());
        }
        for label in &self.pr_only_protect_labels {
            if label.trim().is_empty() || label.len() > 256 {
                return refuse(
                    "pr_only_protect_labels entries must be non-empty strings of at most 256 bytes"
                        .into(),
                );
            }
        }
        let mut names = BTreeSet::new();
        for check in &self.extra_required_checks {
            check.validate()?;
            if !names.insert(&check.name) {
                return refuse(format!(
                    "extra_required_checks names {} more than once",
                    check.name
                ));
            }
        }
        let cycling = self.extra_required_checks.iter();
        if cycling.filter(|check| check.perf_cycles.is_some()).count() > 1 {
            return refuse("only one of extra_required_checks may set perf_cycles".into());
        }
        require_http(&self.github_api_url)?;
        if self.notifier.is_some() && self.telegram.is_some() {
            return refuse("set notifier or its alias telegram, not both".into());
        }
        if let Some(telegram) = self.telegram_sink() {
            telegram.validate()?;
        }
        self.budgets.validate()?;
        if let Some(fallback) = &self.fallback_judge {
            fallback.validate("fallback_judge")?;
        }
        self.judge.validate()
    }

    /// The Telegram chat that gets the alerts, or `None` if they are only recorded.
    pub fn telegram_sink(&self) -> Option<&TelegramConfig> {
        match &self.notifier {
            Some(NotifierConfig::Telegram(telegram)) => Some(telegram),
            Some(NotifierConfig::None {}) => None,
            None => self.telegram.as_ref(),
        }
    }

    /// The statuses of the alerts that are sent, or `None` for all. Other alerts are only recorded.
    pub(crate) fn sent_statuses(&self) -> Option<BTreeSet<AlertStatus>> {
        self.telegram_sink()
            .map_or_else(|| Some(BTreeSet::new()), |sink| sink.alert_filter.clone())
    }

    pub fn control_socket(&self) -> PathBuf {
        self.state_dir.join("control.sock")
    }

    pub fn database(&self) -> PathBuf {
        self.state_dir.join("coordinatord.db")
    }

    pub fn interlock(&self) -> PathBuf {
        self.state_dir.join("emergency-stop.lock")
    }

    pub fn health_file(&self) -> PathBuf {
        self.state_dir.join("health.json")
    }
}

pub(crate) fn require_http(raw: &str) -> CoordResult<Url> {
    let url = Url::parse(raw).map_err(|error| CoordError::Config(format!("{raw}: {error}")))?;
    if !matches!(url.scheme(), "https" | "http") || url.host().is_none() {
        return Err(CoordError::Config(format!("{raw} is not an HTTP URL")));
    }
    Ok(url)
}

impl ExtraRequiredCheck {
    fn validate(&self) -> CoordResult<()> {
        let refuse = |reason: &str| {
            Err(CoordError::Config(format!(
                "extra_required_checks {reason}"
            )))
        };
        if self.name.is_empty() || self.name.len() > 256 || self.name != self.name.trim() {
            return refuse("names must be trimmed, non-empty and at most 256 bytes");
        }
        if self.name.chars().any(char::is_control) {
            return refuse("names must not contain control characters");
        }
        if self.name == PAIR_REVIEW {
            return refuse("cannot name Pair review, which reviewer_app_id pins");
        }
        if self.app_id == 0 {
            return refuse("app_id must be set");
        }
        if !(1..=MAX_PENDING_TIMEOUT_SECS).contains(&self.pending_timeout_secs) {
            return refuse("pending_timeout_secs must be from 1 to 86400");
        }
        if let Some(cycles) = &self.perf_cycles
            && !(1..=MAX_CYCLES).contains(&cycles.max_cycles)
        {
            return refuse("perf_cycles.max_cycles must be from 1 to 4");
        }
        Ok(())
    }
}

impl Budgets {
    fn validate(&self) -> CoordResult<()> {
        let caps = [
            self.max_daily_wakes,
            self.max_wakes_per_issue,
            self.max_lane_attempts_per_issue,
            self.max_review_rounds,
        ];
        if caps.contains(&0) || self.wake_timeout_secs == 0 || self.max_lane_wall_secs == 0 {
            return Err(CoordError::Config("every budget must be at least 1".into()));
        }
        if self.max_lint_repairs > MAX_LINT_REPAIRS {
            return Err(CoordError::Config(format!(
                "max_lint_repairs must be at most {MAX_LINT_REPAIRS}"
            )));
        }
        if !(1..=MAX_REFINE_ROUNDS).contains(&self.max_refine_rounds) {
            return Err(CoordError::Config(format!(
                "max_refine_rounds must be from 1 to {MAX_REFINE_ROUNDS}"
            )));
        }
        Ok(())
    }
}

impl JudgeOverride {
    fn validate(&self, key: &str) -> CoordResult<()> {
        validate_harness_model_effort(self.harness, &self.model, self.effort.as_deref())
            .map_err(|error| CoordError::Config(format!("{key}: {error}")))?;
        if self.harness == HarnessKind::Agy {
            return Err(CoordError::Config(format!(
                "{key}.harness must be claude or codex"
            )));
        }
        if self
            .command
            .as_ref()
            .is_some_and(|path| !path.is_absolute())
        {
            return Err(CoordError::Config(format!(
                "{key}.command must be an absolute path"
            )));
        }
        Ok(())
    }
}

impl JudgeConfig {
    fn validate(&self) -> CoordResult<()> {
        validate_posix_username(&self.user)
            .map_err(|error| CoordError::Config(format!("judge.user: {error}")))?;
        self.model_choice().validate("judge")
    }

    pub(crate) fn model_choice(&self) -> JudgeOverride {
        JudgeOverride {
            harness: self.harness,
            model: self.model.clone(),
            effort: self.effort.clone(),
            command: self.command.clone(),
        }
    }

    /// Refuses to run models as this daemon or as root.
    pub fn require_separate_account(&self) -> CoordResult<()> {
        let uid = resolve_username_uid(&self.user)
            .map_err(|error| CoordError::Startup(format!("judge.user: {error}")))?;
        if uid == 0 || uid == current_euid() {
            return Err(CoordError::Startup(format!(
                "judge.user {} must be an unprivileged account other than this daemon's",
                self.user
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(sink: &str) -> CoordResult<CoordinatorConfig> {
        let yaml = format!(
            "
repo: acme/app
goal_path: /goal.json
state_dir: /state
foremand_socket: /foremand.sock
reviewer_app_id: 1
judge: {{ user: foreman-judge, home: /judge, harness: claude, model: opus, exchange_dir: /srv/judge }}
budgets:
  max_daily_wakes: 1
  max_wakes_per_issue: 1
  max_lane_attempts_per_issue: 1
  max_review_rounds: 1
  wake_timeout_secs: 1
  max_lane_wall_secs: 1
{sink}"
        );
        let config: CoordinatorConfig = serde_yaml_ng::from_str(&yaml)
            .map_err(|error| CoordError::Config(error.to_string()))?;
        config.validate()?;
        Ok(config)
    }

    #[test]
    fn alerts_go_to_telegram_only_if_one_key_names_it() {
        for sink in ["", "notifier: { kind: none }"] {
            assert!(load(sink).unwrap().telegram_sink().is_none(), "{sink}");
        }
        for sink in [
            "telegram: { token_file: /token, chat_id: 9 }",
            "notifier: { kind: telegram, token_file: /token, chat_id: 9 }",
        ] {
            let config = load(sink).unwrap();
            let telegram = config.telegram_sink().unwrap();
            assert_eq!(telegram.token_file, Path::new("/token"), "{sink}");
            assert_eq!(telegram.chat_id, 9, "{sink}");
            assert_eq!(telegram.api_url, default_telegram_api(), "{sink}");
            assert_eq!(telegram.alert_filter, None, "{sink}");
        }
        let filtered = load(
            "notifier: { kind: telegram, token_file: /token, chat_id: 9, alert_filter: [emergency_stop] }",
        );
        assert_eq!(
            filtered.unwrap().telegram_sink().unwrap().alert_filter,
            Some(BTreeSet::from([AlertStatus::EmergencyStop]))
        );
    }

    #[test]
    fn a_notifier_that_is_ambiguous_or_malformed_is_refused() {
        for sink in [
            "notifier: { kind: none }\ntelegram: { token_file: /token, chat_id: 9 }",
            "notifier: { kind: none, token_file: /token }",
            "notifier: { kind: none, alert_filter: [emergency_stop] }",
            "notifier: { kind: telegram, token_file: /token, chat_id: 9, extra: 1 }",
            "notifier: { kind: telegram, token_file: token, chat_id: 9 }",
            "notifier: { kind: telegram, token_file: /token, chat_id: 9, api_url: 'ftp://host' }",
            "notifier: { kind: telegram, token_file: /token, chat_id: 9, alert_filter: [unknown] }",
            "notifier: { kind: telegram }",
            "notifier: { kind: email }",
            "notifier: {}",
            "telegram: { token_file: token, chat_id: 9 }",
            "telegram: { token_file: /token, chat_id: 9, api_url: 'ftp://host' }",
        ] {
            assert!(load(sink).is_err(), "{sink}");
        }
    }
}
