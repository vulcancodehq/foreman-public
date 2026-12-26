//! Facts about ended generations, on their way to the commit that settles them.

use foreman_protocol::LaneExitOutcome;
use foreman_protocol::observability::{GenerationExitCode, GenerationOutcome, StreamMetrics};
use foreman_runtime::PortLease;
use foreman_store::{GenerationExit, LaneRecord};
use tokio::sync::watch;
use tokio::time::{Instant, timeout_at};
use tracing::warn;

use super::supervisor::format_exit_outcome;
use super::{GenerationHandle, LaneLifecycle, persisted_identity};
use crate::harness::NOT_LOGGED_IN_CAUSE;

/// The durable generation that a watched process runs as.
#[derive(Debug, Clone, Copy)]
pub(super) struct BoundGeneration {
    pub(super) generation: u32,
    /// `None` when an earlier daemon started the process.
    pub(super) started: Option<Instant>,
    pub(super) first_observed_pr_ms: Option<u64>,
}

/// Resolves with the metrics of a generation once its whole output has been scanned.
pub(super) type MetricsFeed = watch::Receiver<Option<StreamMetrics>>;

#[derive(Debug, Clone, Copy)]
pub(super) struct ExitMoment {
    at: Instant,
    epoch_ms: i64,
}

impl BoundGeneration {
    pub(super) fn elapsed_ms(self, now: Instant) -> Option<u64> {
        let elapsed = now.saturating_duration_since(self.started?);
        u64::try_from(elapsed.as_millis()).ok()
    }

    pub(super) fn exit(self, outcome: LaneExitOutcome, ended: ExitMoment) -> GenerationExit {
        GenerationExit {
            ended_at_ms: Some(ended.epoch_ms),
            duration_ms: self.elapsed_ms(ended.at),
            first_observed_pr_ms: self.first_observed_pr_ms,
            ..unobserved_exit(
                self.generation,
                match outcome {
                    LaneExitOutcome::Exited { code: 0 } => GenerationExitCode::Zero,
                    LaneExitOutcome::Exited { .. } => GenerationExitCode::Nonzero,
                    LaneExitOutcome::Signaled { .. } => GenerationExitCode::Signaled,
                    LaneExitOutcome::Unknown => GenerationExitCode::Unknown,
                },
                format_exit_outcome(outcome),
            )
        }
    }
}

impl GenerationHandle {
    /// Describes the exit. Output that is still open at `deadline` leaves the metrics unmeasured.
    pub(super) async fn exit(
        &mut self,
        outcome: LaneExitOutcome,
        ended: ExitMoment,
        deadline: Instant,
    ) -> Option<GenerationExit> {
        let mut exit = self.bound?.exit(outcome, ended);
        if let Some(feed) = &mut self.metrics
            && let Ok(Ok(metrics)) = timeout_at(deadline, feed.wait_for(Option::is_some)).await
        {
            exit.metrics = metrics.unwrap_or_default();
        }
        Some(exit)
    }
}

fn unobserved_exit(
    generation: u32,
    exit_code: GenerationExitCode,
    exit_cause: String,
) -> GenerationExit {
    GenerationExit {
        generation,
        exit_code,
        ended_at_ms: None,
        duration_ms: None,
        first_observed_pr_ms: None,
        outcome: None,
        exit_cause: Some(exit_cause),
        rounds_reported: None,
        followups_count: None,
        metrics: StreamMetrics::default(),
    }
}

/// An exit that no daemon watched, so its time is unknown.
pub(super) fn exit_during_restart(generation: u32) -> GenerationExit {
    unobserved_exit(
        generation,
        GenerationExitCode::ExitedDuringRestart,
        "exited_during_restart".to_owned(),
    )
}

/// The resolved result of an attempt, which describes its live generation.
pub(super) struct GenerationResult {
    pub(super) outcome: Option<GenerationOutcome>,
    pub(super) exit_cause: String,
    pub(super) rounds_reported: Option<u64>,
    pub(super) followups_count: Option<u64>,
    /// The exit is the first time that a pull request was found for the attempt.
    pub(super) found_pr: bool,
}

/// Processes that ended, and the port blocks they no longer use.
#[derive(Default)]
pub(super) struct EndedGenerations {
    pub(super) leases: Vec<PortLease>,
    pub(super) live: Option<GenerationExit>,
    /// Superseded and parked generations, whose results nobody resolves.
    pub(super) departed: Vec<GenerationExit>,
}

impl EndedGenerations {
    pub(super) fn settled(
        mut self,
        result: Option<GenerationResult>,
    ) -> (Vec<GenerationExit>, Vec<PortLease>) {
        if let (Some(exit), Some(result)) = (&mut self.live, result) {
            describe_exit(exit, result);
        }
        let exits = self.live.into_iter().chain(self.departed).collect();
        (exits, self.leases)
    }
}

pub(super) fn describe_exit(exit: &mut GenerationExit, result: GenerationResult) {
    if result.exit_cause.contains(NOT_LOGGED_IN_CAUSE) {
        exit.exit_code = GenerationExitCode::NotLoggedIn;
    }
    if result.found_pr {
        exit.first_observed_pr_ms = exit.first_observed_pr_ms.or(exit.duration_ms);
    }
    exit.outcome = result.outcome;
    exit.exit_cause = Some(result.exit_cause);
    exit.rounds_reported = result.rounds_reported;
    exit.followups_count = result.followups_count;
}

impl LaneLifecycle {
    pub(super) fn exit_moment(&self) -> ExitMoment {
        ExitMoment {
            at: Instant::now(),
            epoch_ms: self.now_ms(),
        }
    }

    /// Finds the durable generation of the process that `lane` records.
    pub(super) async fn recorded_generation(&self, lane: &LaneRecord) -> Option<BoundGeneration> {
        let identity = persisted_identity(lane)?;
        let start = lane.start_time_ns;
        self.core
            .store
            .generation_of_process(&lane.attempt_id, identity.pid, start)
            .await
            .unwrap_or_else(|error| {
                warn!(attempt_id = %lane.attempt_id, %error, "failed to find the lane's generation");
                None
            })
            .map(|generation| BoundGeneration {
                generation,
                started: None,
                first_observed_pr_ms: None,
            })
    }

    /// Settles generations whose lane needs no transition, then releases their port blocks.
    pub(super) async fn release_ended(&self, attempt_id: &str, ended: EndedGenerations) {
        let (exits, leases) = ended.settled(None);
        if exits.is_empty() && leases.is_empty() {
            return;
        }
        let ports = leases.iter().map(PortLease::base_port).collect();
        if let Err(error) = self
            .core
            .store
            .release_departed_generations(attempt_id, ports, exits)
            .await
        {
            warn!(attempt_id, %error, "failed to release departing generations");
        }
    }
}
