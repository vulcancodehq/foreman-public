use std::path::PathBuf;

use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use super::{ForemanSource, LogEnd, Query, SourceError, records};
use crate::model::{
    ObserverEvent, SequencedEvent, SidecarKind, SidecarSnapshot, SidecarTranscript, WarningKind,
    canonical_id,
};
use crate::process::{Ended, Invocation};
use crate::text::code;

/// The root helper `vps-observe`, which takes one JSON request on stdin and no arguments.
#[derive(Debug, Clone)]
pub struct VpsObserveSource {
    pub sudo: PathBuf,
    pub helper: PathBuf,
    /// Guest that every request names. Without one, the helper reads its default target.
    pub target: Option<String>,
}

impl ForemanSource for VpsObserveSource {
    fn invocation(&self, query: &Query) -> Option<Invocation> {
        let mut request = match query {
            Query::Status => json!({"verb": "foreman-status"}),
            Query::Lanes(_) => json!({"verb": "foreman-lanes"}),
            Query::Events { since } => json!({"verb": "foreman-events", "since": since}),
            Query::Log { attempt, .. } => {
                json!({"verb": "foreman-log-lane", "attempt_id": attempt})
            }
            Query::Health => json!({"verb": "coord-health"}),
            Query::Sidecars { .. } => json!({"verb": "foreman-sidecars"}),
            Query::Transcript { kind, id, .. } => match kind {
                SidecarKind::Review => json!({"verb": "foreman-log-review", "job_id": id}),
                SidecarKind::Qa => json!({"verb": "foreman-log-qa", "assessment_id": id}),
            },
        };
        if let Some(target) = &self.target {
            request["target"] = json!(target);
        }
        Some(Invocation {
            program: self.sudo.clone(),
            args: vec!["-n".to_owned(), self.helper.to_string_lossy().into_owned()],
            stdin: Some(format!("{request}\n")),
        })
    }

    fn event_parser(&self) -> fn(&[u8]) -> Option<SequencedEvent> {
        event
    }

    fn sidecars(&self, repo: Option<&str>) -> Result<SidecarSnapshot, SourceError> {
        let repo = repo.map(str::to_owned);
        records::sidecars(&self.ask(&Query::Sidecars { repo })?).ok_or(SourceError::Invalid)
    }

    /// The helper has no cursors and always returns all records.
    fn sidecar_transcript(
        &self,
        kind: SidecarKind,
        id: Uuid,
        _: Option<&str>,
    ) -> Result<SidecarTranscript, SourceError> {
        let cursor = None;
        let answer = self.ask(&Query::Transcript { kind, id, cursor })?;
        records::transcript(&answer).ok_or(SourceError::Invalid)
    }
}

fn event(line: &[u8]) -> Option<SequencedEvent> {
    let row: Row = serde_json::from_slice(line).ok()?;
    Some(SequencedEvent {
        seq: row.seq,
        repo: row.repo.clone(),
        event: row.normalized().unwrap_or(ObserverEvent::Other),
    })
}

/// Tells a refused transcript from every other end. Only a refusal is not worth a retry.
pub(super) fn log_end(ended: &Ended) -> LogEnd {
    let refused = ["transcript_disabled:", "policy_revoked:"];
    let is_refusal = |line: &str| {
        line.strip_prefix("vps-observe: ")
            .is_some_and(|reason| refused.iter().any(|code| reason.starts_with(code)))
    };
    if ended.code == Some(2) && ended.stderr.lines().any(is_refusal) {
        LogEnd::Refused
    } else {
        LogEnd::Ended
    }
}

#[derive(Deserialize)]
struct Row {
    seq: i64,
    repo: String,
    event_type: String,
    attempt_id: Option<String>,
    issue: Option<u64>,
    attempt: Option<u32>,
    pr_number: Option<u64>,
    outcome: Option<String>,
    cause: Option<String>,
    reason: Option<String>,
}

impl Row {
    fn normalized(self) -> Option<ObserverEvent> {
        let attempt = self.attempt_id.as_deref().and_then(canonical_id);
        Some(match self.event_type.as_str() {
            "lane_started" => ObserverEvent::LaneStarted {
                attempt: attempt?,
                issue: self.issue?,
            },
            "lane_resumed" => ObserverEvent::LaneResumed {
                attempt: attempt?,
                issue: self.issue?,
                reason: self.reason.as_deref().and_then(code),
            },
            "lane_exited" => ObserverEvent::LaneExited {
                attempt: attempt?,
                outcome: self.outcome,
                cause: self.cause,
                pr: self.pr_number,
            },
            "lane_parked_armed" => ObserverEvent::LaneParked {
                attempt: attempt?,
                pr: self.pr_number,
            },
            "lane_stalled" => self.warning(WarningKind::Stalled)?,
            "lane_overdue" => self.warning(WarningKind::Overdue)?,
            _ => self.pull_request()?,
        })
    }

    fn warning(&self, kind: WarningKind) -> Option<ObserverEvent> {
        Some(ObserverEvent::LaneWarning {
            issue: self.issue?,
            attempt_num: self.attempt?,
            kind,
            minutes: None,
        })
    }

    /// The projection has no head commit, so these events match by pull request alone.
    fn pull_request(&self) -> Option<ObserverEvent> {
        let (pr, head) = (self.pr_number?, None);
        Some(match self.event_type.as_str() {
            "pr_opened" => ObserverEvent::PrOpened {
                pr,
                issues: self.issue.into_iter().collect(),
                head,
                armed: false,
            },
            "approval_armed" => ObserverEvent::ApprovalArmed {
                pr,
                issue: self.issue,
            },
            "acceptance_gate_held" => ObserverEvent::GateHeld { pr, head },
            "pr_head_changed" => ObserverEvent::HeadChanged { pr, head },
            "pr_merged" => ObserverEvent::PrMerged { pr },
            "pr_closed" => ObserverEvent::PrClosed { pr },
            _ => return None,
        })
    }
}
