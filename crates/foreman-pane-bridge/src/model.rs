use std::fmt;
use std::str::FromStr;

use foreman_protocol::{LaneAccount, LaneState};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentRole {
    Lane,
    Design,
    Coordinator,
}

impl AgentRole {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Lane => "lane",
            Self::Design => "design",
            Self::Coordinator => "coordinator",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentState {
    Working,
    Blocked,
    Done,
    Error,
    Idle,
}

impl AgentState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::Blocked => "blocked",
            Self::Done => "done",
            Self::Error => "error",
            Self::Idle => "idle",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockedKind {
    Permission,
    Question,
    Auth,
}

impl BlockedKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Permission => "permission",
            Self::Question => "question",
            Self::Auth => "auth",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("expected lane:<uuid> or coord:<owner>/<repo>")]
pub struct InvalidId;

/// Identifier of a mirrored agent. Its text is safe as one word of a shell command.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct AgentId(String);

impl AgentId {
    pub fn lane(attempt: Uuid) -> Self {
        Self(format!("lane:{attempt}"))
    }

    pub fn coordinator(repo: &str) -> Result<Self, InvalidId> {
        format!("coord:{repo}").parse()
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for AgentId {
    type Err = InvalidId;

    fn from_str(text: &str) -> Result<Self, InvalidId> {
        let valid = match text.split_once(':') {
            Some(("lane", id)) => attempt_id(id).is_some(),
            Some(("coord", repo)) => is_repo(repo),
            _ => false,
        };
        valid.then(|| Self(text.to_owned())).ok_or(InvalidId)
    }
}

impl TryFrom<String> for AgentId {
    type Error = InvalidId;

    fn try_from(text: String) -> Result<Self, InvalidId> {
        text.parse()
    }
}

impl From<AgentId> for String {
    fn from(id: AgentId) -> Self {
        id.0
    }
}

impl fmt::Display for AgentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Accepts only the canonical lowercase form of a version 4 UUID.
pub fn attempt_id(text: &str) -> Option<Uuid> {
    let id = Uuid::parse_str(text).ok()?;
    (id.get_version_num() == 4 && id.to_string() == text).then_some(id)
}

pub fn is_repo(text: &str) -> bool {
    let part = |part: &str| {
        !part.is_empty()
            && part.len() <= 100
            && !part.starts_with(['.', '-'])
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    };
    text.split_once('/')
        .is_some_and(|(owner, name)| part(owner) && part(name))
}

/// What a pane shows about one agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentView {
    pub id: AgentId,
    pub slug: String,
    pub role: AgentRole,
    pub title: String,
    pub state: AgentState,
    pub kind: Option<BlockedKind>,
    pub message: String,
    pub progress: Option<u8>,
    /// Whether the agent still runs. A pane of an ended agent can be dismissed.
    pub live: bool,
}

fn short_name(repo: &str) -> String {
    let name = repo.rsplit('/').next().unwrap_or(repo).to_ascii_lowercase();
    let short = name.chars().filter(char::is_ascii_alphanumeric).take(4);
    short.collect()
}

/// Names a pane `fm-<repo>-<issue>-<uuid6>` within the 32 characters that `hc` allows.
pub fn lane_slug(repo: &str, issue: u64, attempt: Uuid) -> String {
    let id = attempt.simple().to_string();
    let issue = issue.to_string();
    let issue = &issue[issue.len().saturating_sub(16)..];
    format!("fm-{}-{issue}-{}", short_name(repo), &id[..6])
}

pub fn coordinator_slug(repo: &str) -> String {
    format!("fm-{}-coord", short_name(repo))
}

/// A lane as `foreman status` or `foreman lanes` reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneRow {
    pub attempt: Uuid,
    pub repo: String,
    pub issue: u64,
    pub attempt_num: u32,
    pub state: LaneState,
    pub route: Option<String>,
    pub account: Option<LaneAccount>,
    pub pr: Option<u64>,
    pub exit_cause: Option<String>,
    /// Unix seconds.
    pub started_at: Option<i64>,
    pub ended_at: Option<i64>,
}

/// One consistent view of all active lanes and the event cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusSnapshot {
    pub event_cursor: i64,
    pub repos: Vec<String>,
    pub lanes: Vec<LaneRow>,
    pub open_notices: usize,
    /// False if a row was unreadable, so that an absent lane proves nothing.
    pub complete: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WarningKind {
    Stalled,
    Overdue,
}

/// The events that change a pane, in one form for both sources.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ObserverEvent {
    LaneStarted {
        attempt: Uuid,
        issue: u64,
    },
    LaneResumed {
        attempt: Uuid,
        issue: u64,
        reason: Option<String>,
    },
    LaneExited {
        attempt: Uuid,
        outcome: Option<String>,
        cause: Option<String>,
        pr: Option<u64>,
    },
    LaneParked {
        attempt: Uuid,
        pr: Option<u64>,
    },
    LaneWarning {
        issue: u64,
        attempt_num: u32,
        kind: WarningKind,
        minutes: Option<u64>,
    },
    PrOpened {
        pr: u64,
        issues: Vec<u64>,
        head: Option<String>,
        armed: bool,
    },
    ApprovalArmed {
        pr: u64,
        issue: Option<u64>,
    },
    GateHeld {
        pr: u64,
        head: Option<String>,
    },
    HeadChanged {
        pr: u64,
        head: Option<String>,
    },
    PrMerged {
        pr: u64,
    },
    PrClosed {
        pr: u64,
    },
    /// An event without effect on a pane. It still advances the cursor.
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SequencedEvent {
    pub seq: i64,
    pub repo: String,
    pub event: ObserverEvent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogStream {
    Stdout,
    Stderr,
    Meta,
}

/// One line for a pane. The text is free of controls and at most [`MAX_DISPLAY_BYTES`] long.
///
/// [`MAX_DISPLAY_BYTES`]: crate::text::MAX_DISPLAY_BYTES
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogLine {
    pub stream: LogStream,
    pub text: String,
}

impl LogLine {
    pub fn meta(text: impl Into<String>) -> Self {
        Self {
            stream: LogStream::Meta,
            text: text.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogEnding {
    /// The generation ended, or Foreman stopped watching it.
    Generation,
    /// The log is full, so nothing more is stored for this attempt.
    Cap,
}

/// A parsed lane log record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogRecord {
    /// Generation and sequence number. Messages of the `foreman` command have none.
    pub position: Option<(u32, u64)>,
    pub line: LogLine,
    pub ending: Option<LogEnding>,
    pub designer: bool,
    pub model: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ActiveJudge {
    pub role: String,
    pub issue: u64,
}

/// The last status that `foreman-coordinatord` wrote. Ages are in seconds.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct CoordinatorHealth {
    pub loop_heartbeat_at: i64,
    pub daemon_sync_age: Option<i64>,
    #[serde(default)]
    pub oldest_undelivered_alert_age: Option<i64>,
    pub draining: bool,
    pub emergency_stopped: bool,
    pub wakes_today: u64,
    pub open_judges: u64,
    pub open_lanes: u64,
    pub undelivered_alerts: u64,
    pub uncertain_alerts: u64,
    #[serde(default)]
    pub oldest_undelivered_at: Option<i64>,
    #[serde(default)]
    pub active_judge: Option<ActiveJudge>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs_fit_the_name_rule_of_hc() {
        let id = Uuid::parse_str("a1b2c3d4-4f89-41d3-9a0c-0305e82c3301").unwrap();
        assert_eq!(
            lane_slug("vulcancodehq/prospector", 3576, id),
            "fm-pros-3576-a1b2c3"
        );
        for (repo, issue) in [("a/___", 1), ("a/Ünï.X", u64::MAX), ("x/-Foo_Bar", 0)] {
            let slug = lane_slug(repo, issue, id);
            assert!(slug.len() <= 32, "{slug}");
            assert!(
                slug.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
                "{slug}"
            );
        }
    }

    #[test]
    fn identifiers_are_single_safe_words() {
        for id in [
            "lane:3f2504e0-4f89-41d3-9a0c-0305e82c3301",
            "coord:vulcancodehq/prospector",
        ] {
            assert_eq!(id.parse::<AgentId>().unwrap().as_str(), id);
        }
        for id in [
            "lane:3F2504E0-4F89-41D3-9A0C-0305E82C3301",
            "lane:3f2504e0-4f89-11d3-9a0c-0305e82c3301",
            "lane:x; rm -rf /",
            "coord:a/b c",
            "coord:a/$(id)",
            "coord:a",
            "coord:../b",
            "judge:a/b",
            "",
        ] {
            assert_eq!(id.parse::<AgentId>(), Err(InvalidId), "{id}");
        }
    }
}
