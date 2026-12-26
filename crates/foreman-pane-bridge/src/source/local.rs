use std::path::PathBuf;

use foreman_protocol::events::{LaneExitOutcome, WatchEvent};
use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

use super::{ForemanSource, Query, SidecarSockets, SourceError};
use crate::model::{
    ObserverEvent, SequencedEvent, SidecarKind, SidecarSnapshot, SidecarTranscript, WarningKind,
};
use crate::process::Invocation;

/// The `foreman` command and the sidecars of this machine.
#[derive(Debug, Clone)]
pub struct LocalForemanSource {
    pub foreman: PathBuf,
    pub sidecars: SidecarSockets,
}

impl ForemanSource for LocalForemanSource {
    fn invocation(&self, query: &Query) -> Option<Invocation> {
        let args = match query {
            Query::Status => vec!["status".to_owned(), "--json".to_owned()],
            Query::Lanes(repo) => vec!["lanes".to_owned(), repo.clone(), "--json".to_owned()],
            Query::Events { since } => ["events", "--since", &since.to_string(), "--json"]
                .map(str::to_owned)
                .to_vec(),
            Query::Log { repo, attempt } => [
                "logs",
                "lane",
                &attempt.to_string(),
                "--repo",
                repo,
                "--json",
                "--follow",
            ]
            .map(str::to_owned)
            .to_vec(),
            Query::Health | Query::Sidecars { .. } | Query::Transcript { .. } => return None,
        };
        Some(Invocation {
            program: self.foreman.clone(),
            args,
            stdin: None,
        })
    }

    fn event_parser(&self) -> fn(&[u8]) -> Option<SequencedEvent> {
        event
    }

    fn sidecars(&self, repo: Option<&str>) -> Result<SidecarSnapshot, SourceError> {
        Ok(self.sidecars.list(repo))
    }

    fn sidecar_transcript(
        &self,
        kind: SidecarKind,
        id: Uuid,
        cursor: Option<&str>,
    ) -> Result<SidecarTranscript, SourceError> {
        self.sidecars.transcript(kind, id, cursor)
    }
}

#[derive(Deserialize)]
struct Envelope {
    seq: i64,
    repo: String,
    event: Value,
}

fn event(line: &[u8]) -> Option<SequencedEvent> {
    let envelope: Envelope = serde_json::from_slice(line).ok()?;
    // A newer daemon can send events that this version does not know.
    let event = WatchEvent::deserialize(envelope.event).map_or(ObserverEvent::Other, normalized);
    Some(SequencedEvent {
        seq: envelope.seq,
        repo: envelope.repo,
        event,
    })
}

fn normalized(event: WatchEvent) -> ObserverEvent {
    match event {
        WatchEvent::LaneStarted {
            issue, attempt_id, ..
        } => ObserverEvent::LaneStarted {
            attempt: attempt_id,
            issue,
        },
        WatchEvent::LaneResumed {
            issue,
            attempt_id,
            reason,
            ..
        } => ObserverEvent::LaneResumed {
            attempt: attempt_id,
            issue,
            reason: Some(reason.as_str().to_owned()),
        },
        WatchEvent::LaneExited {
            attempt_id,
            exit,
            outcome,
            pr,
            details,
            ..
        } => ObserverEvent::LaneExited {
            attempt: attempt_id,
            outcome: outcome.or_else(|| Some(process_outcome(exit).to_owned())),
            cause: details.cause,
            pr,
        },
        WatchEvent::LaneParkedArmed {
            attempt_id,
            pr_number,
            ..
        } => ObserverEvent::LaneParked {
            attempt: attempt_id,
            pr: Some(pr_number),
        },
        WatchEvent::LaneStalled {
            issue,
            attempt,
            minutes,
            ..
        } => warning(WarningKind::Stalled, issue, attempt, minutes),
        WatchEvent::LaneOverdue {
            issue,
            attempt,
            minutes,
            ..
        } => warning(WarningKind::Overdue, issue, attempt, minutes),
        event => pull_request(event),
    }
}

fn warning(kind: WarningKind, issue: u64, attempt_num: u32, minutes: u64) -> ObserverEvent {
    ObserverEvent::LaneWarning {
        issue,
        attempt_num,
        kind,
        minutes: Some(minutes),
    }
}

const fn process_outcome(exit: LaneExitOutcome) -> &'static str {
    match exit {
        LaneExitOutcome::Exited { .. } => "exited",
        LaneExitOutcome::Signaled { .. } => "signaled",
        LaneExitOutcome::Unknown => "unknown",
    }
}

fn pull_request(event: WatchEvent) -> ObserverEvent {
    match event {
        WatchEvent::PrOpened {
            issue,
            pr_number,
            mut issues,
            armed,
            head_sha,
            ..
        } => {
            issues.extend(issue);
            ObserverEvent::PrOpened {
                pr: pr_number,
                issues,
                head: Some(head_sha),
                armed,
            }
        }
        WatchEvent::ApprovalArmed {
            pr_number, issue, ..
        } => ObserverEvent::ApprovalArmed {
            pr: pr_number,
            issue: Some(issue),
        },
        WatchEvent::AcceptanceGateHeld {
            pr_number,
            head_sha,
            ..
        } => ObserverEvent::GateHeld {
            pr: pr_number,
            head: Some(head_sha),
        },
        WatchEvent::PrHeadChanged {
            pr_number,
            head_sha,
            ..
        } => ObserverEvent::HeadChanged {
            pr: pr_number,
            head: Some(head_sha),
        },
        WatchEvent::PrMerged { pr_number, .. } => ObserverEvent::PrMerged { pr: pr_number },
        WatchEvent::PrClosed { pr_number, .. } => ObserverEvent::PrClosed { pr: pr_number },
        _ => ObserverEvent::Other,
    }
}
