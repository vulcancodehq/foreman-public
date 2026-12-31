use std::fmt;
use std::str::FromStr;

use foreman_protocol::observability::{AssessmentStatus, CaptureStatus, TranscriptStatus};
use foreman_protocol::telemetry::ExportHarness;
use foreman_protocol::{DisplayKind, LaneAccount, LaneState};
use serde::{Deserialize, Serialize};
use uuid::{Uuid, Variant};

use crate::text::code;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentRole {
    Lane,
    Design,
    Review,
    Qa,
    Coordinator,
}

impl AgentRole {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Lane => "lane",
            Self::Design => "design",
            Self::Review => "review",
            Self::Qa => "qa",
            Self::Coordinator => "coordinator",
        }
    }
}

/// The program whose logo `hc` shows for a pane. The closed set keeps a status frame bounded.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OscApp {
    Claude,
    Codex,
    Antigravity,
    Deepseek,
    #[default]
    Foreman,
}

impl OscApp {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Antigravity => "antigravity",
            Self::Deepseek => "deepseek",
            Self::Foreman => "foreman",
        }
    }

    /// A DeepSeek model wins over the harness that runs it, and a known harness over the route.
    pub fn resolve(
        model: Option<&str>,
        harness: Option<ExportHarness>,
        route: Option<&str>,
    ) -> Self {
        if model.is_some_and(is_deepseek) {
            return Self::Deepseek;
        }
        harness
            .and_then(Self::of_harness)
            .or_else(|| route.and_then(Self::of_route))
            .unwrap_or_default()
    }

    const fn of_harness(harness: ExportHarness) -> Option<Self> {
        match harness {
            ExportHarness::Claude => Some(Self::Claude),
            ExportHarness::Codex => Some(Self::Codex),
            ExportHarness::Agy => Some(Self::Antigravity),
            ExportHarness::Explicit | ExportHarness::Unknown => None,
        }
    }

    fn of_route(route: &str) -> Option<Self> {
        match route.to_ascii_lowercase().as_str() {
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "agy" => Some(Self::Antigravity),
            _ => None,
        }
    }
}

fn is_deepseek(model: &str) -> bool {
    let model = model.to_ascii_lowercase();
    let mut segments = model.rsplit('/');
    let name = segments.next();
    name.is_some_and(|name| name.starts_with("deepseek"))
        || segments.any(|provider| provider == "deepseek")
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
#[error("expected lane:<uuid>, review:<uuid>, qa:<uuid> or coord:<owner>/<repo>")]
pub struct InvalidId;

/// Identifier of a mirrored agent. Its text is safe as one word of a shell command.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct AgentId(String);

impl AgentId {
    pub fn lane(attempt: Uuid) -> Self {
        Self(format!("lane:{attempt}"))
    }

    pub fn review(job: Uuid) -> Self {
        Self(format!("review:{job}"))
    }

    pub fn qa(assessment: Uuid) -> Self {
        Self(format!("qa:{assessment}"))
    }

    /// Every spelling of a repository gives the same identifier. A parsed one keeps its case.
    pub fn coordinator(repo: &str) -> Result<Self, InvalidId> {
        format!("coord:{}", repo.to_ascii_lowercase()).parse()
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_coordinator(&self) -> bool {
        self.0.starts_with("coord:")
    }
}

impl FromStr for AgentId {
    type Err = InvalidId;

    fn from_str(text: &str) -> Result<Self, InvalidId> {
        let valid = match text.split_once(':') {
            Some(("lane" | "review" | "qa", id)) => canonical_id(id).is_some(),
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
pub fn canonical_id(text: &str) -> Option<Uuid> {
    let id = Uuid::parse_str(text).ok()?;
    let is_v4 = id.get_version_num() == 4 && id.get_variant() == Variant::RFC4122;
    (is_v4 && id.to_string() == text).then_some(id)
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
    pub repo: String,
    pub slug: String,
    pub role: AgentRole,
    pub app: OscApp,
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
    slug(repo, &last_digits(issue), attempt)
}

/// Names a pane `fm-<repo>-r<pr>-<uuid6>`.
pub fn review_slug(repo: &str, pr: Option<u64>, job: Uuid) -> String {
    let pr = pr.map_or("r".to_owned(), |pr| format!("r{}", last_digits(pr)));
    slug(repo, &pr, job)
}

/// Names a pane `fm-<repo>-q<pr>-<uuid6>`, or `fm-<repo>-qa-<uuid6>` without a pull request.
pub fn qa_slug(repo: &str, pr: Option<u64>, assessment: Uuid) -> String {
    let pr = pr.map_or("qa".to_owned(), |pr| format!("q{}", last_digits(pr)));
    slug(repo, &pr, assessment)
}

fn last_digits(number: u64) -> String {
    let digits = number.to_string();
    digits[digits.len().saturating_sub(16)..].to_owned()
}

fn slug(repo: &str, subject: &str, id: Uuid) -> String {
    let id = id.simple().to_string();
    format!("fm-{}-{subject}-{}", short_name(repo), &id[..6])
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
    /// `pair:implement`, `pair:design` or `custom`.
    pub skill: Option<String>,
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
    #[serde(default)]
    pub kind: DisplayKind,
    /// The missing output that the text stands for.
    #[serde(skip)]
    pub gap: Option<Gap>,
}

const GAP_REASONS: [&str; 8] = [
    "oversized_record",
    "undecodable_utf8",
    "unterminated_eof",
    "stream_loss",
    "pem_block",
    "unknown_after_loss",
    "pipe_drop",
    "recorder_drop",
];

/// Output that Foreman left out of a log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gap {
    event: String,
    reason: Option<&'static str>,
    bytes: u64,
    count: u64,
}

impl Gap {
    /// Drops a reason that Foreman does not give.
    pub fn new(event: &str, reason: Option<&str>, bytes: u64) -> Self {
        Self {
            event: code(event).unwrap_or_else(|| "record_suppressed".to_owned()),
            reason: GAP_REASONS.into_iter().find(|known| Some(*known) == reason),
            bytes,
            count: 1,
        }
    }

    /// Adds `next` if it is of the same sort. Known and unknown sizes do not mix, so that a sum
    /// is never too low.
    pub fn absorb(&mut self, next: &Self) -> bool {
        let is_same = self.event == next.event
            && self.reason == next.reason
            && (self.bytes == 0) == (next.bytes == 0);
        if is_same {
            self.bytes = self.bytes.saturating_add(next.bytes);
            self.count = self.count.saturating_add(next.count);
        }
        is_same
    }

    fn text(&self) -> String {
        let size = (self.bytes > 0).then(|| format!("{} KiB", self.bytes.div_ceil(1024)));
        let count = (self.count > 1).then(|| format!("{} times", self.count));
        let details: Vec<_> = [self.reason.map(str::to_owned), size, count]
            .into_iter()
            .flatten()
            .collect();
        if details.is_empty() {
            format!("[{}]", self.event)
        } else {
            format!("[{}: {}]", self.event, details.join(", "))
        }
    }
}

impl From<Gap> for LogLine {
    fn from(gap: Gap) -> Self {
        Self {
            gap: Some(gap.clone()),
            ..Self::meta(gap.text())
        }
    }
}

impl LogLine {
    /// A line without a style of its own. It looks like the other lines of its stream.
    pub fn plain(stream: LogStream, text: impl Into<String>) -> Self {
        Self {
            stream,
            text: text.into(),
            kind: DisplayKind::Plain,
            gap: None,
        }
    }

    pub fn styled(kind: DisplayKind, text: impl Into<String>) -> Self {
        Self {
            kind,
            ..Self::plain(LogStream::Stdout, text)
        }
    }

    pub fn meta(text: impl Into<String>) -> Self {
        Self::plain(LogStream::Meta, text)
    }

    /// The style of the line, which its stream decides if it has none.
    pub const fn style(&self) -> DisplayKind {
        match (self.kind, self.stream) {
            (DisplayKind::Plain, LogStream::Stderr) => DisplayKind::Stderr,
            (DisplayKind::Plain, LogStream::Meta) => DisplayKind::Meta,
            (kind, _) => kind,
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

/// Who runs a generation. A fact that its record lacks is unknown, not unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenerationStart {
    pub designer: bool,
    pub harness: Option<ExportHarness>,
    pub model: Option<String>,
}

/// A parsed lane log record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogRecord {
    /// Generation and sequence number. Messages of the `foreman` command have none.
    pub position: Option<(u32, u64)>,
    /// Empty if the record only carries telemetry.
    pub lines: Vec<LogLine>,
    pub ending: Option<LogEnding>,
    pub generation_start: Option<GenerationStart>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewState {
    Queued,
    Running,
    Completed,
    Failed,
    Stale,
    Cancelled,
}

impl ReviewState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Stale => "stale",
            Self::Cancelled => "cancelled",
        }
    }
}

/// What a sidecar last said about its job. All texts are short codes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SidecarStatus {
    Review {
        is_discussion: bool,
        round: u32,
        state: ReviewState,
        phase: Option<String>,
        verdict: Option<String>,
    },
    Qa {
        status: AssessmentStatus,
        passed: u64,
        failed: u64,
        total: u64,
    },
}

/// A review job or a Visual QA assessment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SidecarRow {
    pub id: Uuid,
    pub repo: String,
    pub pr: Option<u64>,
    #[serde(default)]
    pub origin_issue: Option<u64>,
    #[serde(default)]
    pub corr_issue: Option<u64>,
    #[serde(default)]
    pub harness: Option<ExportHarness>,
    pub model: Option<String>,
    pub error: Option<String>,
    pub status: SidecarStatus,
}

impl SidecarRow {
    pub fn agent_id(&self) -> AgentId {
        match self.status {
            SidecarStatus::Review { .. } => AgentId::review(self.id),
            SidecarStatus::Qa { .. } => AgentId::qa(self.id),
        }
    }

    pub const fn service(&self) -> SidecarKind {
        match self.status {
            SidecarStatus::Review { .. } => SidecarKind::Review,
            SidecarStatus::Qa { .. } => SidecarKind::Qa,
        }
    }

    pub const fn is_active(&self) -> bool {
        matches!(
            self.status,
            SidecarStatus::Review {
                state: ReviewState::Queued | ReviewState::Running,
                ..
            } | SidecarStatus::Qa {
                status: AssessmentStatus::Running,
                ..
            }
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidecarKind {
    Review,
    Qa,
}

/// The newest jobs of the sidecars that answered.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SidecarSnapshot {
    pub rows: Vec<SidecarRow>,
    /// Why a sidecar that is installed did not answer.
    pub failures: Vec<String>,
}

/// A part of the output of the model calls that a job finished.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidecarTranscript {
    pub status: TranscriptStatus,
    pub capture_status: Option<CaptureStatus>,
    /// The lines of each stored record, which can be none.
    pub records: Vec<Vec<LogLine>>,
    pub next_cursor: Option<String>,
    /// Whether `records` starts at the first record, whatever cursor was given.
    pub full_snapshot: bool,
}

impl SidecarTranscript {
    /// Whether the next read after this answer to `cursor` can go on without a repeated record.
    pub fn advances_from(&self, cursor: Option<&str>) -> bool {
        let next = self.next_cursor.as_deref();
        let passes_records = self.records.is_empty() || (next.is_some() && next != cursor);
        match self.status {
            _ if self.full_snapshot => true,
            TranscriptStatus::Ok => next.is_some() && passes_records,
            TranscriptStatus::Eof => passes_records,
            TranscriptStatus::StaleCursor
            | TranscriptStatus::Pruned
            | TranscriptStatus::Unavailable => true,
        }
    }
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
        let repo = "vulcancodehq/prospector";
        for (slug, expected) in [
            (review_slug(repo, Some(9), id), "fm-pros-r9-a1b2c3"),
            (qa_slug(repo, Some(9), id), "fm-pros-q9-a1b2c3"),
            (qa_slug(repo, None, id), "fm-pros-qa-a1b2c3"),
            (
                review_slug(repo, Some(u64::MAX), id),
                "fm-pros-r6744073709551615-a1b2c3",
            ),
        ] {
            assert_eq!(slug, expected);
            assert!(slug.len() <= 32, "{slug}");
        }
    }

    #[test]
    fn identifiers_are_single_safe_words() {
        for id in [
            "lane:3f2504e0-4f89-41d3-9a0c-0305e82c3301",
            "review:3f2504e0-4f89-41d3-9a0c-0305e82c3301",
            "qa:3f2504e0-4f89-41d3-9a0c-0305e82c3301",
            "coord:vulcancodehq/prospector",
        ] {
            assert_eq!(id.parse::<AgentId>().unwrap().as_str(), id);
        }
        for id in [
            "lane:3F2504E0-4F89-41D3-9A0C-0305E82C3301",
            "lane:3f2504e0-4f89-11d3-9a0c-0305e82c3301",
            "lane:x; rm -rf /",
            "review:3F2504E0-4F89-41D3-9A0C-0305E82C3301",
            "review:3f2504e0-4f89-41d3-ca0c-0305e82c3301",
            "qa:3f2504e04f8941d39a0c0305e82c3301",
            "qa:",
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
