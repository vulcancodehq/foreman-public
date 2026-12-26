use std::collections::BTreeMap;

use super::{Effect, backoff_ms};
use crate::model::{AgentId, LogEnding, LogLine, LogRecord};
use crate::source::LogEnd;

const LIVE_ATTEMPTS: u32 = 8;
const ENDED_ATTEMPTS: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    Running {
        token: u64,
    },
    Waiting {
        at: i64,
    },
    /// Nothing more is expected until the lane resumes or the next snapshot.
    Idle,
}

/// The log reader of one attempt.
#[derive(Debug)]
struct Follow {
    stage: Stage,
    /// Generation and sequence number of the last shown record.
    position: Option<(u32, u64)>,
    /// A resume happened after this generation, so its records are not the wanted ones.
    newer_than: Option<u32>,
    ending: Option<LogEnding>,
    attempts: u32,
    refusal_shown: bool,
}

impl Follow {
    const fn new() -> Self {
        Self {
            stage: Stage::Waiting { at: i64::MIN },
            position: None,
            newer_than: None,
            ending: None,
            attempts: 0,
            refusal_shown: false,
        }
    }
}

#[derive(Default)]
pub(super) struct Follows(BTreeMap<AgentId, Follow>);

impl Follows {
    pub(super) fn id(&self, token: u64) -> Option<&AgentId> {
        let mut follows = self.0.iter();
        follows
            .find(|(_, follow)| follow.stage == Stage::Running { token })
            .map(|(id, _)| id)
    }

    /// Whether an entry needs a reader now, because it is new or its wait is over.
    pub(super) fn wants_start(&self, id: &AgentId, now: i64) -> bool {
        self.0
            .get(id)
            .is_none_or(|follow| matches!(follow.stage, Stage::Waiting { at } if at <= now))
    }

    pub(super) fn start(&mut self, id: &AgentId, token: u64) {
        let follow = self.0.entry(id.clone()).or_insert_with(Follow::new);
        follow.stage = Stage::Running { token };
    }

    /// Drops the reader of an earlier generation and asks for a newer one.
    pub(super) fn restart(&mut self, id: &AgentId) -> Option<Effect> {
        let follow = self.0.get_mut(id)?;
        let stopped = stop(follow);
        follow.stage = Stage::Waiting { at: i64::MIN };
        follow.newer_than = follow.position.map(|(generation, _)| generation);
        follow.ending = None;
        follow.attempts = 0;
        follow.refusal_shown = false;
        stopped
    }

    /// Lets an idle reader of a running lane try again, unless its log is full.
    pub(super) fn retry(&mut self, id: &AgentId) {
        if let Some(follow) = self.0.get_mut(id)
            && follow.stage == Stage::Idle
            && follow.ending != Some(LogEnding::Cap)
        {
            follow.stage = Stage::Waiting { at: i64::MIN };
            follow.attempts = 0;
        }
    }

    pub(super) fn remove(&mut self, id: &AgentId) -> Option<Effect> {
        stop(&self.0.remove(id)?)
    }

    /// Returns the pane of a record that is new and belongs to the current reader.
    pub(super) fn accept(&mut self, token: u64, record: &LogRecord) -> Option<AgentId> {
        let id = self.id(token)?.clone();
        let follow = self.0.get_mut(&id)?;
        let Some(position) = record.position else {
            return Some(id);
        };
        if follow.position.is_some_and(|last| position <= last) {
            return None;
        }
        if follow.newer_than.is_some_and(|old| position.0 > old) {
            follow.newer_than = None;
        }
        follow.position = Some(position);
        follow.ending = record.ending;
        follow.attempts = 0;
        follow.refusal_shown = false;
        Some(id)
    }

    pub(super) fn on_end(
        &mut self,
        token: u64,
        end: LogEnd,
        is_live: bool,
        now: i64,
    ) -> Option<Effect> {
        let id = self.id(token)?.clone();
        let follow = self.0.get_mut(&id)?;
        follow.stage = Stage::Idle;
        if end == LogEnd::Refused {
            let shown = std::mem::replace(&mut follow.refusal_shown, true);
            let line = LogLine::meta("transcript disabled by host policy");
            return (!shown).then_some(Effect::Show(id, line));
        }
        let attempts = if is_live {
            LIVE_ATTEMPTS
        } else {
            ENDED_ATTEMPTS
        };
        let is_over = follow.ending.is_some() && follow.newer_than.is_none();
        if !is_over && follow.attempts < attempts {
            follow.stage = Stage::Waiting {
                at: now + backoff_ms(follow.attempts),
            };
            follow.attempts += 1;
        }
        None
    }
}

fn stop(follow: &Follow) -> Option<Effect> {
    match follow.stage {
        Stage::Running { token } => Some(Effect::Unfollow { token }),
        Stage::Waiting { .. } | Stage::Idle => None,
    }
}
