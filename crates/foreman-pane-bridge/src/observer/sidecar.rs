use std::collections::BTreeMap;

use foreman_protocol::observability::{AssessmentStatus, CaptureStatus, TranscriptStatus};
use serde::{Deserialize, Serialize};

use super::entry::{expires_at, with};
use super::{Effect, backoff_ms};
use crate::model::{
    AgentId, AgentRole, AgentState, AgentView, LogLine, OscApp, ReviewState, SidecarRow,
    SidecarStatus, SidecarTranscript, qa_slug, review_slug,
};
use crate::source::Query;
use crate::text::clean;

/// How long a running job may be absent from the listings before nothing is known about it.
const ABSENT_MS: i64 = 10 * 60 * 1000;
/// Reads of a transcript after its job ended that may fail or find it still open.
const ENDED_ATTEMPTS: u32 = 5;
const INCOMPLETE: &str = "[transcript is incomplete]";
const NOTE: &str = "output appears after each model call ends, not while it runs";

/// A tracked review job or assessment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SidecarEntry {
    pub row: SidecarRow,
    /// The job was running and is not listed any more.
    pub is_lost: bool,
    /// Since when the job is over, in milliseconds. `None` while it runs.
    pub retained_at: Option<i64>,
    #[serde(skip)]
    absent_since: Option<i64>,
}

impl SidecarEntry {
    pub(super) const fn new(row: SidecarRow) -> Self {
        Self {
            row,
            is_lost: false,
            retained_at: None,
            absent_since: None,
        }
    }

    pub const fn is_live(&self) -> bool {
        self.retained_at.is_none()
    }

    pub(super) fn update(&mut self, row: SidecarRow, now: i64) {
        let before = self.state();
        self.row = row;
        self.is_lost = false;
        self.absent_since = None;
        if self.row.is_active() {
            self.retained_at = None;
        } else if self.is_live() || self.state() != before {
            self.retained_at = Some(now);
        }
    }

    pub(super) fn miss(&mut self, now: i64) {
        let since = *self.absent_since.get_or_insert(now);
        if self.is_live() && now - since >= ABSENT_MS {
            self.is_lost = true;
            self.retained_at = Some(now);
        }
    }

    pub(super) fn expires_at(&self, done_retention_ms: i64) -> Option<i64> {
        expires_at(self.state(), self.retained_at, done_retention_ms)
    }

    pub fn state(&self) -> AgentState {
        if self.is_lost {
            return AgentState::Done;
        }
        match &self.row.status {
            SidecarStatus::Review { state, .. } => match state {
                ReviewState::Queued | ReviewState::Running => AgentState::Working,
                ReviewState::Completed | ReviewState::Stale | ReviewState::Cancelled => {
                    AgentState::Done
                }
                ReviewState::Failed => AgentState::Error,
            },
            SidecarStatus::Qa { status, .. } => match status {
                AssessmentStatus::Running => AgentState::Working,
                AssessmentStatus::Completed
                | AssessmentStatus::AlreadyAssessed
                | AssessmentStatus::Skipped => AgentState::Done,
                AssessmentStatus::Partial => AgentState::Blocked,
                AssessmentStatus::Failed
                | AssessmentStatus::Cancelled
                | AssessmentStatus::Interrupted => AgentState::Error,
            },
        }
    }

    pub fn message(&self) -> String {
        if self.is_lost {
            return "not listed any more, outcome unknown".to_owned();
        }
        let error = self.row.error.as_deref();
        match &self.row.status {
            SidecarStatus::Review {
                is_discussion,
                round,
                state,
                phase,
                verdict,
            } => {
                let name = if *is_discussion { "discuss" } else { "review" };
                let pr = self.row.pr.map_or(String::new(), |pr| format!("PR #{pr} "));
                let place = format!("{pr}r{round}");
                match state {
                    ReviewState::Queued => format!("{name} queued ({place})"),
                    ReviewState::Running => {
                        let doing = if *is_discussion {
                            "discussing"
                        } else {
                            "reviewing"
                        };
                        let phase = phase.as_ref().map(|phase| format!(", {phase}"));
                        format!("{doing} ({place}{})", phase.unwrap_or_default())
                    }
                    ReviewState::Completed => {
                        let verdict = verdict.as_deref().unwrap_or(state.as_str());
                        format!("{name} {verdict} ({place})")
                    }
                    ReviewState::Failed | ReviewState::Stale | ReviewState::Cancelled => {
                        with(&format!("{name} {}", state.as_str()), error)
                    }
                }
            }
            SidecarStatus::Qa {
                status,
                passed,
                failed,
                total,
            } => match status {
                AssessmentStatus::Partial => {
                    format!("QA partial ({passed}/{total}, {failed} failed)")
                }
                AssessmentStatus::Failed
                | AssessmentStatus::Cancelled
                | AssessmentStatus::Interrupted => with(&format!("QA {status}"), error),
                AssessmentStatus::Running
                | AssessmentStatus::Completed
                | AssessmentStatus::AlreadyAssessed
                | AssessmentStatus::Skipped => format!("QA {status} ({passed}/{total})"),
            },
        }
    }

    /// The job and its outcome, without the details that change while it runs.
    pub(super) fn headline(&self) -> String {
        let pr = self.row.pr.map_or(String::new(), |pr| format!(" PR #{pr}"));
        let (job, outcome) = match &self.row.status {
            SidecarStatus::Review {
                is_discussion,
                round,
                state,
                verdict,
                ..
            } => {
                let name = if *is_discussion { "discuss" } else { "review" };
                let verdict = verdict.as_deref();
                let verdict = verdict.filter(|_| *state == ReviewState::Completed);
                let outcome = verdict.unwrap_or(state.as_str()).to_owned();
                (format!("{name}{pr} r{round}"), outcome)
            }
            SidecarStatus::Qa {
                status,
                passed,
                total,
                ..
            } => {
                let is_running = *status == AssessmentStatus::Running;
                let passed = (!is_running).then(|| format!("{passed}/{total}"));
                let outcome = with(&status.to_string(), passed.as_deref());
                (format!("QA{pr}"), outcome)
            }
        };
        if self.is_lost {
            return format!("{job} not listed any more");
        }
        with(&format!("{job} {outcome}"), self.row.error.as_deref())
    }

    /// `fallback_issue` names the pane if the job itself tells no issue.
    pub(super) fn view(&self, fallback_issue: Option<u64>) -> AgentView {
        let row = &self.row;
        let issue = row.origin_issue.or(row.corr_issue).or(fallback_issue);
        let (role, slug, what) = match row.status {
            SidecarStatus::Review {
                is_discussion,
                round,
                ..
            } => (
                AgentRole::Review,
                review_slug(&row.repo, is_discussion, issue, row.pr, round),
                "review",
            ),
            SidecarStatus::Qa { .. } => (AgentRole::Qa, qa_slug(&row.repo, issue, row.pr), "QA"),
        };
        let name = row.repo.rsplit('/').next().unwrap_or(&row.repo);
        let pr = row.pr.map_or(String::new(), |pr| format!(" PR #{pr}"));
        let title = with(&format!("{name}{pr} {what}"), row.model.as_deref());
        AgentView {
            id: row.agent_id(),
            repo: row.repo.clone(),
            slug,
            role,
            app: OscApp::resolve(row.model.as_deref(), row.harness, None),
            title: clean(&title, crate::osc::MAX_TITLE_BYTES),
            state: self.state(),
            kind: None,
            message: clean(&self.message(), crate::osc::MAX_MESSAGE_BYTES),
            progress: None,
            live: self.is_live(),
        }
    }
}

/// What came of asking for a transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptAnswer {
    Page(SidecarTranscript),
    /// The policy of the host does not grant this transcript.
    Refused,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    Due(i64),
    /// `is_last` if the job was already over, so that the answer can hold all its output.
    Asked {
        is_last: bool,
    },
    Over,
    Refused,
}

/// The reader of one transcript. Records are counted from the first one, so that a reader that
/// starts again shows none twice.
struct Poll {
    stage: Stage,
    cursor: Option<String>,
    /// Number of records before `cursor`.
    at: usize,
    shown: usize,
    /// Reads after the end of the job that did not complete the transcript.
    attempts: u32,
    has_restarted: bool,
    is_noted: bool,
}

impl Poll {
    const fn new(due_at: i64) -> Self {
        Self {
            stage: Stage::Due(due_at),
            cursor: None,
            at: 0,
            shown: 0,
            attempts: 0,
            has_restarted: false,
            is_noted: false,
        }
    }

    /// Tries again later. Gives up after some attempts once the job is over.
    fn retry(&mut self, is_last: bool, later: i64) -> bool {
        self.attempts += u32::from(is_last);
        let gives_up = self.attempts >= ENDED_ATTEMPTS;
        self.stage = if gives_up {
            Stage::Over
        } else {
            Stage::Due(later)
        };
        gives_up
    }

    fn take(&mut self, page: SidecarTranscript) -> Vec<LogLine> {
        if page.full_snapshot {
            self.at = 0;
        }
        let known = self.shown.saturating_sub(self.at);
        self.at += page.records.len();
        self.shown = self.shown.max(self.at);
        self.cursor = page.next_cursor.or(self.cursor.take());
        page.records.into_iter().skip(known).flatten().collect()
    }

    fn on_page(
        &mut self,
        page: SidecarTranscript,
        is_last: bool,
        (now, later): (i64, i64),
    ) -> Vec<LogLine> {
        match page.status {
            TranscriptStatus::Ok | TranscriptStatus::Eof => {
                let is_whole = page.status == TranscriptStatus::Eof || page.full_snapshot;
                let advances = page.next_cursor.is_some() && page.next_cursor != self.cursor;
                let is_open = page.capture_status == Some(CaptureStatus::Active);
                let mut lines = self.take(page);
                if !is_whole && advances {
                    self.stage = Stage::Due(now);
                } else if is_whole && !(is_last && is_open) {
                    self.has_restarted = false;
                    self.stage = if is_last {
                        Stage::Over
                    } else {
                        Stage::Due(later)
                    };
                } else if self.retry(is_last, later) {
                    lines.push(LogLine::meta(INCOMPLETE));
                }
                lines
            }
            TranscriptStatus::StaleCursor => {
                self.cursor = None;
                self.at = 0;
                if !std::mem::replace(&mut self.has_restarted, true) {
                    self.stage = Stage::Due(now);
                } else if self.retry(is_last, later) {
                    return vec![LogLine::meta(INCOMPLETE)];
                }
                Vec::new()
            }
            TranscriptStatus::Pruned => {
                self.stage = Stage::Over;
                vec![LogLine::meta("[transcript pruned]")]
            }
            TranscriptStatus::Unavailable if is_last => {
                self.stage = Stage::Over;
                vec![LogLine::meta("[transcript unavailable]")]
            }
            TranscriptStatus::Unavailable => {
                self.stage = Stage::Due(later);
                Vec::new()
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Polls(BTreeMap<AgentId, Poll>);

impl Polls {
    pub(super) fn start(&mut self, id: AgentId, due_at: i64) {
        self.0.entry(id).or_insert_with(|| Poll::new(due_at));
    }

    /// Asks again at once, because the job ended or runs again.
    pub(super) fn hurry(&mut self, id: &AgentId, now: i64) {
        if let Some(poll) = self.0.get_mut(id) {
            poll.attempts = 0;
            if matches!(poll.stage, Stage::Due(_) | Stage::Over) {
                poll.stage = Stage::Due(now);
            }
        }
    }

    pub(super) fn remove(&mut self, id: &AgentId) {
        self.0.remove(id);
    }

    pub(super) fn ask(&mut self, entry: &SidecarEntry, now: i64) -> Vec<Effect> {
        let id = entry.row.agent_id();
        let Some(poll) = self.0.get_mut(&id) else {
            return Vec::new();
        };
        if !matches!(poll.stage, Stage::Due(at) if at <= now) {
            return Vec::new();
        }
        poll.stage = Stage::Asked {
            is_last: !entry.is_live(),
        };
        let query = Effect::Ask(Query::Transcript {
            kind: entry.row.service(),
            id: entry.row.id,
            cursor: poll.cursor.clone(),
        });
        let note = !std::mem::replace(&mut poll.is_noted, true);
        let note = note.then(|| Effect::Show(id, LogLine::meta(NOTE)));
        note.into_iter().chain([query]).collect()
    }

    /// Returns the lines that were not shown yet.
    pub(super) fn answer(
        &mut self,
        entry: &SidecarEntry,
        answer: TranscriptAnswer,
        (now, every): (i64, i64),
    ) -> Vec<LogLine> {
        let Some(poll) = self.0.get_mut(&entry.row.agent_id()) else {
            return Vec::new();
        };
        let Stage::Asked { is_last } = poll.stage else {
            return Vec::new();
        };
        let ended_meanwhile = !is_last && !entry.is_live();
        let later = if ended_meanwhile { now } else { now + every };
        match answer {
            TranscriptAnswer::Refused => {
                poll.stage = Stage::Refused;
                vec![LogLine::meta("transcript disabled by host policy")]
            }
            TranscriptAnswer::Page(page) if page.advances_from(poll.cursor.as_deref()) => {
                poll.on_page(page, is_last, (now, later))
            }
            TranscriptAnswer::Page(_) | TranscriptAnswer::Failed => {
                let later = later.max(now + backoff_ms(poll.attempts));
                let gives_up = poll.retry(is_last, later);
                let line = LogLine::meta("[transcript could not be read]");
                gives_up.then_some(line).into_iter().collect()
            }
        }
    }
}
