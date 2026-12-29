//! Facts about ended generations, on their way to the commit that settles them.

use foreman_protocol::observability::{
    GenerationExitCode, GenerationOutcome, LiveOccupancy, StreamActivity, StreamMetrics,
};
use foreman_protocol::{LaneExitOutcome, WatchEvent};
use foreman_runtime::PortLease;
use foreman_store::{GenerationExit, LaneRecord, PullRecord, StoreResult};
use tokio::sync::broadcast::{self, error::RecvError};
use tokio::sync::watch;
use tokio::time::{Instant, timeout_at};
use tracing::{info, warn};

use super::linked_pulls::infer_pull;
use super::supervisor::format_exit_outcome;
use super::{GenerationHandle, LaneLifecycle, persisted_identity};
use crate::core::PersistedWatchEvent;
use crate::harness::NOT_LOGGED_IN_CAUSE;
use crate::snapshot_builder::summarize_reviews;

/// The durable generation that a watched process runs as.
#[derive(Debug, Clone, Copy)]
pub(super) struct BoundGeneration {
    pub(super) generation: u32,
    /// `None` when an earlier daemon started the process.
    pub(super) started: Option<Instant>,
    pub(super) first_observed_pr_ms: Option<u64>,
}

pub(super) type ScanReport = (StreamMetrics, StreamActivity);

/// Occupancy so far, and the number of turns that ended cleanly.
pub(super) type OccupancyReading = (LiveOccupancy, u64);

/// Resolves with the report of a generation once its whole output has been scanned.
pub(super) type MetricsFeed = watch::Receiver<Option<ScanReport>>;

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

/// Waits until a turn ends cleanly, or until a change request, whose pull request it returns. Missed
/// events may have held one. `None` means that the output ended.
async fn next_checkpoint(
    occupancy: &mut watch::Receiver<OccupancyReading>,
    events: &mut broadcast::Receiver<PersistedWatchEvent>,
    clean_turns: &mut u64,
) -> Option<Option<(String, u64)>> {
    loop {
        tokio::select! {
            biased;
            ended = occupancy.wait_for(|(_, ended)| ended > clean_turns) => {
                *clean_turns = ended.ok()?.1;
                return Some(None);
            }
            event = events.recv() => match event.map(|event| event.event) {
                Ok(WatchEvent::ReviewChangesRequested { repo, pr_number, .. }) => {
                    return Some(Some((repo, pr_number)));
                }
                Ok(_) => {}
                Err(RecvError::Lagged(_)) => return Some(None),
                Err(RecvError::Closed) => return None,
            },
        }
    }
}

impl GenerationHandle {
    /// Describes the exit and logs what was observed of it. Output that is still open at
    /// `deadline` leaves the metrics unmeasured.
    pub(super) async fn exit(
        &mut self,
        attempt_id: &str,
        outcome: LaneExitOutcome,
        ended: ExitMoment,
        deadline: Instant,
    ) -> Option<GenerationExit> {
        let mut exit = self.bound?.exit(outcome, ended);
        let mut activity = None;
        if let Some(feed) = &mut self.metrics
            && let Ok(Ok(scan)) = timeout_at(deadline, feed.wait_for(Option::is_some)).await
        {
            (exit.metrics, activity) = scan.map(|(m, a)| (m, Some(a))).unwrap_or_default();
        }
        info!(
            attempt_id,
            generation = exit.generation,
            result_observed = activity.map(|seen| seen.result_observed),
            scanner_lost = activity.map(|seen| seen.scanner_lost),
            committed_park = self.phase.is_parked(),
            "lane generation exit observed"
        );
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
    /// Whether the lane left a valid result.
    pub(super) lane_reported: bool,
}

/// Processes that ended, and the port blocks they no longer use.
#[derive(Default)]
pub(super) struct EndedGenerations {
    pub(super) leases: Vec<PortLease>,
    pub(super) live: Option<GenerationExit>,
    pub(super) live_was_parked: bool,
    /// Superseded and parked generations, whose results nobody resolves.
    pub(super) departed: Vec<GenerationExit>,
}

impl EndedGenerations {
    pub(super) fn settled(
        mut self,
        result: Option<GenerationResult>,
    ) -> (Vec<GenerationExit>, Vec<PortLease>) {
        if let (Some(exit), Some(mut result)) = (&mut self.live, result) {
            if self.live_was_parked && !result.lane_reported {
                result.outcome = None;
            }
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
    /// Warns once for each context-rot threshold that a generation has crossed when a turn ends
    /// cleanly or its pull request gets a change request. It never acts on the lane.
    pub(super) async fn watch_context_rot(&self, attempt_id: &str, watched: u64) -> Option<()> {
        let (generation, mut occupancy) = self.reporting_feed(attempt_id, watched).await?;
        let mut events = self.core.subscribe_events();
        let (mut turns_due, mut cycles_due, mut clean_turns) = (true, true, 0);
        while turns_due || cycles_due {
            let next = next_checkpoint(&mut occupancy, &mut events, &mut clean_turns);
            let changed_pr = next.await?;
            let (pr, review_fix_cycles) = self.review_fix_cycles(attempt_id).await;
            if changed_pr.is_some() && changed_pr != pr {
                continue;
            }
            let assistant_turns = occupancy.borrow().0.assistant_turns.unwrap_or(0);
            let many_turns = turns_due && assistant_turns >= 60;
            let many_cycles = cycles_due && review_fix_cycles >= 2;
            if many_turns || many_cycles {
                warn!(
                    attempt_id,
                    generation, assistant_turns, review_fix_cycles, "lane context may be degrading"
                );
            }
            turns_due &= !many_turns;
            cycles_due &= !many_cycles;
        }
        Some(())
    }

    /// Waits until the generation's harness has reported anything. An unknown one never does.
    async fn reporting_feed(
        &self,
        attempt_id: &str,
        watched: u64,
    ) -> Option<(u32, watch::Receiver<OccupancyReading>)> {
        let (bound, mut occupancy) = {
            let lanes = self.active_lanes.lock().await;
            let handle = lanes.get(attempt_id)?.generation(watched)?;
            (handle.bound?, handle.live_occupancy.clone()?)
        };
        let reports = occupancy.wait_for(|seen| seen.0.usage_reporting.is_some());
        reports.await.ok()?;
        Some((bound.generation, occupancy))
    }

    /// The lane's recorded or only linked pull request, and the change requests made on it.
    async fn review_fix_cycles(&self, attempt_id: &str) -> (Option<(String, u64)>, u64) {
        let store = &self.core.store;
        let read = async {
            let Some(lane) = store.get_lane(attempt_id).await? else {
                return Ok((None, 0));
            };
            let pulls = store.list_pulls(&lane.repo, None).await?;
            let inferred = || infer_pull(&pulls, lane.issue, None).ok().flatten();
            let number = lane.pr_number.or_else(inferred);
            let pull = pulls.iter().find(|pull| Some(pull.number) == number);
            let rounds =
                |pull: &PullRecord| summarize_reviews(&pull.reviews_json).changes_requested_rounds;
            let cycles = pull.map_or(0, rounds);
            StoreResult::Ok((number.map(|number| (lane.repo, number)), cycles))
        };
        read.await.unwrap_or_else(|error| {
            warn!(attempt_id, %error, "failed to read the lane's review cycles");
            (None, 0)
        })
    }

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
