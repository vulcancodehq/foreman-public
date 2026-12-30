use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use foreman_harness::{ClaudeProviderFailure, claude_provider_failure};
use foreman_protocol::observability::{LiveOccupancy, StreamMetrics};
use foreman_protocol::{HarnessKind, LaneAccount, LaneExitOutcome, LaneState, NoticeKind};
use foreman_runtime::{
    OutputChunk, OutputStream, OutputTailBuffer, PortLease, ProcessIdentity, RuntimeError,
    StopAction, is_exited_group_denial,
};
use foreman_store::{
    ExitCommit, ExitNotice, LaneRecord, LaneThreadIdUpdate, LaneTransition, NewFinding,
    NoticeRecord, PullRecord, RepoRecord, RouteExhaustionRecord, can_transition_lane_state,
    format_rfc3339_utc,
};
use nix::errno::Errno;
use nix::sys::signal::killpg;
use nix::unistd::Pid;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tokio::time::{Instant, timeout_at};
use tracing::warn;
use uuid::Uuid;

use crate::error::{ForemandError, ForemandResult};
use crate::harness::{
    FOREMAN_RESULT_FILENAME, NOT_LOGGED_IN_CAUSE, ThreadIdStreamScanner, ended_not_logged_in,
};
use crate::workspace_access::{
    LaneResultFile, LaneResultFileError, account_dir, is_lane_tmp_name, lane_tmp_prefix,
};

use super::lane_result::{ExitLane, ReadReport, ResolvedExit};
use super::linked_pulls::{infer_pull, linked_pull};
use super::output_log::{CaptureEnd, EndReason, GenerationCapture};
use super::telemetry::{
    BoundGeneration, EndedGenerations, ExitMoment, MetricsFeed, OccupancyReading, ScanReport,
};
use super::verify::DefaultMerges;
use super::{
    AutoParkedProcess, GenerationHandle, GenerationPhase, LaneLifecycle, LaneSelector,
    RetireLaneOutcome, StopResult, is_terminal_state, parse_attempt_uuid, parse_cap,
    persisted_identity,
};

const DEFAULT_RATE_LIMIT_RESET_SECS: u64 = 60 * 60;
const OUTPUT_DRAIN: Duration = Duration::from_secs(1);
const SHUTDOWN_DRAIN: Duration = Duration::from_secs(10);
const SHUTDOWN_KILL_WINDOW: Duration = Duration::from_secs(1);
const SHUTDOWN_SETTLEMENT_WINDOW: Duration = Duration::from_millis(250);

#[derive(Clone, Copy)]
enum Teardown {
    Normal {
        action: StopAction,
        revoke: RevokeTiming,
    },
    Shutdown {
        grace: Duration,
        deadline: Instant,
    },
}

enum TmpdirSweep<'a> {
    AccountRoot(&'a Path),
    WorkspaceSiblings(&'a Path),
}

impl Teardown {
    fn revoke_timing(self) -> RevokeTiming {
        match self {
            Self::Normal { revoke, .. } => revoke,
            Self::Shutdown { .. } => RevokeTiming::AfterExit,
        }
    }

    fn action(self) -> StopAction {
        match self {
            Self::Normal { action, .. } => action,
            Self::Shutdown { grace, deadline } => {
                let grace = grace.min(
                    deadline
                        .saturating_duration_since(Instant::now())
                        .saturating_sub(SHUTDOWN_KILL_WINDOW),
                );
                if grace.is_zero() {
                    StopAction::Kill
                } else {
                    StopAction::TermThenKill { grace }
                }
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RevokeTiming {
    BeforeSignal,
    AfterSignal,
    AfterExit,
}

struct ProcessTarget {
    identity: ProcessIdentity,
    generation: Option<u64>,
}

impl From<&GenerationHandle> for ProcessTarget {
    fn from(generation: &GenerationHandle) -> Self {
        Self {
            identity: generation.identity,
            generation: Some(generation.watch_generation),
        }
    }
}

struct StopTargets {
    live: Option<ProcessTarget>,
    departing: Vec<ProcessTarget>,
    caps: HashSet<Uuid>,
}

#[derive(Default)]
struct StopProgress {
    primary_exit: Option<LaneExitOutcome>,
    stopped_live: Option<LaneExitOutcome>,
    survivors_remain: bool,
    first_err: Option<ForemandError>,
    ended: EndedGenerations,
}

pub(super) struct StoppedGenerations {
    exit: Option<LaneExitOutcome>,
    survivors_remain: bool,
    pub(super) capability_revoked: bool,
    pub(super) ended: EndedGenerations,
}

pub(super) struct WatchTarget {
    pub(super) phase: GenerationPhase,
    pub(super) attempt_id: Uuid,
    pub(super) repo: String,
    pub(super) issue: u64,
    pub(super) account: LaneAccount,
    pub(super) cap_id: Option<Uuid>,
    pub(super) cap_exp_unix: Option<i64>,
}

pub(super) struct GenerationAttachment {
    pub(super) target: WatchTarget,
    pub(super) identity: ProcessIdentity,
    pub(super) port_lease: Option<PortLease>,
    pub(super) tmpdir: Option<PathBuf>,
    pub(super) exit_rx: oneshot::Receiver<LaneExitOutcome>,
    pub(super) bound: Option<BoundGeneration>,
    pub(super) output_pump: Option<OutputPumpConfig>,
}

struct ExitedGeneration {
    lane: Option<LaneRecord>,
    departing: bool,
    ended: EndedGenerations,
    result: LaneResultFile,
}

struct ExitWatcher {
    target: WatchTarget,
    identity: ProcessIdentity,
    attempt_key: String,
    generation: u64,
    exit_rx: oneshot::Receiver<LaneExitOutcome>,
    output: Option<WatchedOutput>,
    login_check: Option<LoginCheck>,
}

/// The running output pump of a generation, and the log it feeds.
struct WatchedOutput {
    pump: JoinSet<()>,
    metrics: MetricsFeed,
    capture: Arc<GenerationCapture>,
    tail: OutputTailBuffer,
    generation: u32,
}

impl ExitWatcher {
    async fn drain_output(&mut self) -> Option<ExitFailure> {
        let deadline = Instant::now() + OUTPUT_DRAIN;
        let failure = match self.login_check.take() {
            Some(check) => check.failure(self.target.account, deadline).await,
            None => None,
        };
        if let Some(output) = &mut self.output {
            let _ = timeout_at(deadline, output.metrics.wait_for(Option::is_some)).await;
        }
        failure
    }
}

pub(super) struct OutputPumpConfig {
    pub(super) output_rx: mpsc::Receiver<OutputChunk>,
    pub(super) tail: OutputTailBuffer,
    pub(super) capture: GenerationCapture,
    pub(super) login_check: Option<LoginCheck>,
    pub(super) active_harness: Option<HarnessKind>,
    pub(super) occupancy: OccupancyFeed,
    pub(super) previous_thread: Option<String>,
    pub(super) expected_route: String,
    pub(super) expected_capability_id: String,
}

pub(super) struct OccupancyFeed {
    configured_window: Option<u64>,
    published: OccupancyReading,
    sender: watch::Sender<OccupancyReading>,
}

impl OccupancyFeed {
    pub(super) fn new(configured_window: Option<u64>) -> Self {
        let occupancy = StreamMetrics::default().live_occupancy(configured_window);
        let published = (occupancy, 0);
        Self {
            configured_window,
            published,
            sender: watch::Sender::new(published),
        }
    }

    fn publish(&mut self, scanner: &ThreadIdStreamScanner) {
        let activity = scanner.activity();
        let occupancy = LiveOccupancy {
            usage_reporting: activity.usage_reporting,
            assistant_turns: activity.assistant_turns,
            tool_calls: activity.tool_calls,
            ..scanner.metrics().live_occupancy(self.configured_window)
        };
        let next = (occupancy, activity.clean_turns);
        if next != self.published {
            self.published = next;
            self.sender.send_replace(next);
        }
    }
}

struct ThreadIdTarget {
    attempt_key: String,
    generation: u64,
    route: String,
    pid: u32,
    capability_id: String,
}

pub(super) struct LoginCheck {
    pub(super) harness: HarnessKind,
    pub(super) tail: OutputTailBuffer,
    pub(super) drained: watch::Receiver<bool>,
    pub(super) attempt_spent: bool,
}

/// What the last output of a process says about why it ended.
#[derive(Clone, Copy)]
enum ExitFailure {
    NotLoggedIn { attempt_spent: bool },
    RateLimited { retry_after_secs: Option<u64> },
    InsufficientCredits,
}

/// An exhaustion mark that names the lane's route if the provider is unknown.
struct ExhaustionMark {
    provider: Option<String>,
    reason: &'static str,
    reset_at: Option<i64>,
}

impl ExhaustionMark {
    fn record(self, lane: &LaneRecord, now: i64) -> RouteExhaustionRecord {
        let key = match self.provider {
            Some(provider) => format!("provider:{provider}"),
            None => format!("route:{}", lane.route.trim()),
        };
        RouteExhaustionRecord {
            role: "implementer".to_owned(),
            harness: HarnessKind::Claude.as_str().to_owned(),
            route: key.to_ascii_lowercase(),
            reason: self.reason.to_owned(),
            reset_at: self.reset_at,
            marked_at: now,
        }
    }
}

impl LoginCheck {
    async fn failure(mut self, account: LaneAccount, deadline: Instant) -> Option<ExitFailure> {
        let _ = timeout_at(deadline, self.drained.wait_for(|done| *done)).await;
        let tail = |stream| self.tail.snapshot(stream);
        let stdout = tail(OutputStream::Stdout);
        let not_logged_in = ExitFailure::NotLoggedIn {
            attempt_spent: self.attempt_spent,
        };
        if ended_not_logged_in(self.harness, &stdout, &tail(OutputStream::Stderr)) {
            return Some(not_logged_in);
        }
        if (self.harness, account) != (HarnessKind::Claude, LaneAccount::Routed) {
            return None;
        }
        Some(match claude_provider_failure(&stdout)? {
            ClaudeProviderFailure::Auth => not_logged_in,
            ClaudeProviderFailure::InsufficientCredits => ExitFailure::InsufficientCredits,
            ClaudeProviderFailure::RateLimited { retry_after_secs } => {
                ExitFailure::RateLimited { retry_after_secs }
            }
        })
    }
}

#[derive(Clone, Copy)]
enum StopSettlement {
    Operator,
    Shutdown,
}

impl StopSettlement {
    fn default_cause(self) -> &'static str {
        match self {
            Self::Operator => "stopped",
            Self::Shutdown => "daemon_shutdown",
        }
    }
}

impl LaneLifecycle {
    pub(crate) fn signal_shutdown(&self) {
        self.shutdown_tx.send_replace(true);
    }
    pub async fn tracked_attempt_ids(&self) -> HashSet<String> {
        let mut set: HashSet<String> = self
            .active_lanes
            .lock()
            .await
            .iter()
            .filter(|(_, s)| s.live.is_some())
            .map(|(id, _)| id.clone())
            .collect();
        set.extend(self.in_flight_attempts.lock().await.iter().cloned());
        set
    }
    /// Occupancy that the attempt's live generation has reported so far, if `capability_id` is the
    /// capability of that generation.
    pub async fn live_occupancy(
        &self,
        attempt_id: Uuid,
        capability_id: Uuid,
    ) -> Option<LiveOccupancy> {
        let lanes = self.active_lanes.lock().await;
        let (live, occupancy) = lanes.get(&attempt_id.to_string())?.live_occupancy()?;
        (live == capability_id).then_some(occupancy)
    }
    /// Occupancy of every live generation that has one, with its capability ID, by attempt ID.
    pub async fn live_occupancies(&self) -> HashMap<String, (Uuid, LiveOccupancy)> {
        let lanes = self.active_lanes.lock().await;
        lanes
            .iter()
            .filter_map(|(id, lane)| Some((id.clone(), lane.live_occupancy()?)))
            .collect()
    }
    pub(super) async fn live_phase(&self, attempt_id: &str) -> Option<GenerationPhase> {
        self.active_lanes
            .lock()
            .await
            .get(attempt_id)?
            .live
            .as_ref()
            .map(|g| g.phase)
    }
    pub async fn departing_generation_count(&self, attempt_id: &str) -> usize {
        self.active_lanes
            .lock()
            .await
            .get(attempt_id)
            .map_or(0, |s| s.departing.len())
    }
    pub(super) fn stop_grace(&self) -> StopAction {
        StopAction::TermThenKill {
            grace: self.core.config.default_stop_grace,
        }
    }
    pub(super) async fn try_transition_lane(&self, attempt_id: &str, transition: LaneTransition) {
        let target = transition.target_state();
        if let Err(err) = self
            .core
            .store
            .transition_lane(attempt_id, transition)
            .await
        {
            warn!(attempt_id, ?target, error = %err, "failed to persist lane transition");
        }
    }
    pub(super) async fn try_reclaim_workspace(&self, path: &Path, account: LaneAccount) -> bool {
        self.reclaimer
            .reclaim(path, account)
            .await
            .unwrap_or_else(|err| {
                warn!(path = %path.display(), error = %err, "failed to reclaim workspace");
                false
            })
    }
    pub(super) async fn reclaim_tmpdir(&self, tmpdir: Option<PathBuf>, account: LaneAccount) {
        if let Some(path) = tmpdir {
            self.try_reclaim_workspace(&path, account).await;
        }
    }

    /// Preserves the attempt's tmpdirs while any attached generation has an unknown tmpdir.
    pub(super) async fn sweep_orphaned_lane_tmpdirs(
        &self,
        ws_path: Option<&str>,
        attempt_id: &str,
        account: LaneAccount,
    ) {
        let live_tmpdirs = {
            let map = self.active_lanes.lock().await;
            map.get(attempt_id).map_or_else(
                || Some(Vec::new()),
                |st| {
                    st.live
                        .iter()
                        .chain(&st.departing)
                        .map(|g| g.tmpdir.clone())
                        .collect::<Option<Vec<_>>>()
                },
            )
        };
        let Some(live_tmpdirs) = live_tmpdirs else {
            return;
        };
        if let Ok(id) = Uuid::try_parse(attempt_id) {
            self.sweep_account_tmpdirs(attempt_id, account, lane_tmp_prefix(id))
                .await;
        }
        let Some(ws) = ws_path.map(Path::new) else {
            return;
        };
        let prefix = format!(".tmp-{attempt_id}-");
        self.sweep_tmpdirs(
            TmpdirSweep::WorkspaceSiblings(ws),
            account,
            &prefix,
            live_tmpdirs,
        )
        .await;
    }

    async fn sweep_account_tmpdirs(&self, attempt_id: &str, account: LaneAccount, prefix: String) {
        let lock = self.lane_tmpdir_locks.get((account, prefix.clone()));
        let _guard = lock.lock().await;
        match self
            .has_tmpdir_prefix_collision(attempt_id, account, &prefix[1..])
            .await
        {
            Ok(false) => {}
            Ok(true) => return,
            Err(error) => {
                warn!(attempt_id, %error, "failed to check for lane tmpdir prefix collisions");
                return;
            }
        }
        let root = self.reclaimer.workspaces_root().join(account_dir(account));
        let live_tmpdirs = self
            .active_lanes
            .lock()
            .await
            .values()
            .flat_map(|lane| lane.live.iter().chain(&lane.departing))
            .filter_map(|generation| generation.tmpdir.as_ref())
            .filter(|path| path.parent() == Some(root.as_path()))
            .cloned()
            .collect();
        self.sweep_tmpdirs(
            TmpdirSweep::AccountRoot(&root),
            account,
            &prefix,
            live_tmpdirs,
        )
        .await;
    }

    async fn sweep_tmpdirs(
        &self,
        source: TmpdirSweep<'_>,
        account: LaneAccount,
        prefix: &str,
        live_tmpdirs: Vec<PathBuf>,
    ) {
        let keep = live_tmpdirs
            .iter()
            .filter_map(|dir| dir.file_name()?.to_str())
            .filter(|name| name.starts_with(prefix))
            .map(str::to_owned)
            .collect();
        let (parent, restricted) = match source {
            TmpdirSweep::WorkspaceSiblings(ws) => {
                let Some(parent) = ws.parent() else {
                    return;
                };
                (
                    parent,
                    self.reclaimer
                        .reclaim_restricted_siblings(ws, account, prefix, keep)
                        .await,
                )
            }
            TmpdirSweep::AccountRoot(root) => (
                root,
                self.reclaimer
                    .reclaim_restricted_lane_tmpdirs(account, prefix, keep)
                    .await,
            ),
        };
        if let Some(result) = restricted {
            if let Err(error) = result {
                warn!(path = %parent.display(), %error, "failed to reclaim orphaned lane tmpdirs");
            }
            return;
        }
        self.sweep_local_tmpdirs(parent, account, live_tmpdirs, |name| {
            (matches!(source, TmpdirSweep::WorkspaceSiblings(_)) || is_lane_tmp_name(name))
                && name.to_str().is_some_and(|s| s.starts_with(prefix))
        })
        .await;
    }

    async fn has_tmpdir_prefix_collision(
        &self,
        attempt_id: &str,
        account: LaneAccount,
        hex_prefix: &str,
    ) -> ForemandResult<bool> {
        let store = &self.core.store;
        let collides = |other: &str| {
            other != attempt_id
                && other
                    .get(..hex_prefix.len())
                    .is_some_and(|s| s.eq_ignore_ascii_case(hex_prefix))
        };
        if store
            .list_active_lanes(None)
            .await?
            .iter()
            .any(|lane| lane.account == account && collides(&lane.attempt_id))
        {
            return Ok(true);
        }
        for (other, _) in store.list_departing_lane_processes().await? {
            if collides(&other)
                && store
                    .get_lane(&other)
                    .await?
                    .is_none_or(|lane| lane.account == account)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn sweep_local_tmpdirs(
        &self,
        parent: &Path,
        account: LaneAccount,
        live_tmpdirs: Vec<PathBuf>,
        selected: impl Fn(&OsStr) -> bool,
    ) {
        let mut preserved = HashSet::new();
        for td in live_tmpdirs {
            if let Ok(canon) = fs::canonicalize(&td) {
                preserved.insert(canon);
            }
            preserved.insert(td);
        }
        let Ok(mut entries) = tokio::fs::read_dir(parent).await else {
            return;
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let name = entry.file_name();
            if !selected(&name) {
                continue;
            }
            let path = entry.path();
            let is_preserved = preserved.contains(&path)
                || fs::canonicalize(&path).is_ok_and(|c| preserved.contains(&c));
            if !is_preserved {
                let _ = self.try_reclaim_workspace(&path, account).await;
            }
        }
    }
    pub(super) async fn revoke_cap(&self, cap_id: Uuid, exp_unix: Option<i64>) -> bool {
        self.core
            .revoke_or_enqueue_capability(cap_id, exp_unix)
            .await
            .unwrap_or_else(|err| {
                warn!(%cap_id, error = %err, "failed to persist queued revocation");
                false
            })
    }
    pub(super) async fn revoke_all(&self, caps: impl IntoIterator<Item = Uuid>) -> bool {
        let mut any = false;
        for id in caps {
            any |= self.revoke_cap(id, None).await;
        }
        any
    }
    async fn snapshot_targets(&self, lane: &LaneRecord) -> StopTargets {
        let mut caps: HashSet<Uuid> = parse_cap(lane.capability_id.as_deref())
            .into_iter()
            .collect();
        let map = self.active_lanes.lock().await;
        let Some(st) = map.get(&lane.attempt_id) else {
            return StopTargets {
                live: None,
                departing: Vec::new(),
                caps,
            };
        };
        caps.extend(st.live.as_ref().and_then(|g| g.capability_id));
        caps.extend(st.departing.iter().filter_map(|g| g.capability_id));
        StopTargets {
            live: st.live.as_ref().map(ProcessTarget::from),
            departing: st.departing.iter().map(ProcessTarget::from).collect(),
            caps,
        }
    }

    async fn persist_generation_thread_id(&self, target: &ThreadIdTarget, thread_id: &str) -> bool {
        let key = target.attempt_key.as_str();
        let should_persist = {
            let map = self.active_lanes.lock().await;
            map.get(key).is_some_and(|lane| match &lane.live {
                Some(live) => live.watch_generation == target.generation,
                None => lane
                    .departing
                    .iter()
                    .any(|generation| generation.watch_generation == target.generation),
            })
        };
        if !should_persist {
            return false;
        }
        self.core
            .store
            .update_lane_thread_id_if_matches(LaneThreadIdUpdate {
                attempt_id: key,
                thread_id,
                expected_route: &target.route,
                expected_pid: target.pid,
                expected_capability_id: &target.capability_id,
            })
            .await
            .inspect_err(|err| {
                warn!(attempt_id = key, error = %err, "failed to persist captured lane thread_id");
            })
            .unwrap_or(false)
    }

    pub(super) async fn attach_generation(self: &Arc<Self>, attachment: GenerationAttachment) {
        let GenerationAttachment {
            target,
            identity,
            port_lease,
            tmpdir,
            exit_rx,
            bound,
            output_pump,
        } = attachment;
        let attempt_key = target.attempt_id.to_string();
        let generation = self.next_watch_generation.fetch_add(1, Ordering::SeqCst) + 1;
        let (scan_done, metrics) = watch::channel(None);
        let handle = GenerationHandle {
            identity,
            port_lease,
            capability_id: target.cap_id,
            cap_exp_unix: target.cap_exp_unix,
            tmpdir,
            watch_generation: generation,
            bound,
            metrics: output_pump.is_some().then(|| metrics.clone()),
            live_occupancy: output_pump
                .as_ref()
                .map(|pump| pump.occupancy.sender.subscribe()),
            phase: target.phase,
        };
        self.active_lanes
            .lock()
            .await
            .entry(attempt_key.clone())
            .or_default()
            .attach(handle);

        let (output, login_check) = match output_pump.zip(bound) {
            Some((pump, bound)) => {
                let target = ThreadIdTarget {
                    attempt_key: attempt_key.clone(),
                    generation,
                    route: pump.expected_route,
                    pid: identity.pid,
                    capability_id: pump.expected_capability_id,
                };
                let capture = Arc::new(pump.capture);
                let tail = pump.tail.clone();
                let scanner = ThreadIdStreamScanner::new(pump.active_harness)
                    .after_thread(pump.previous_thread);
                let mut tasks = JoinSet::new();
                let (lc, feed) = (Arc::clone(self), Arc::clone(&capture));
                tasks.spawn(async move {
                    let scan = (target, scanner, pump.occupancy, scan_done);
                    lc.pump_output(scan, &feed, (pump.output_rx, tail)).await;
                });
                let output = WatchedOutput {
                    pump: tasks,
                    metrics,
                    capture,
                    tail: pump.tail,
                    generation: bound.generation,
                };
                (Some(output), pump.login_check)
            }
            None => (None, None),
        };
        let watcher = ExitWatcher {
            target,
            identity,
            attempt_key,
            generation,
            exit_rx,
            output,
            login_check,
        };
        let lc = Arc::clone(self);
        let shutdown = self.shutdown_tx.subscribe();
        let mut tasks = self.exit_tasks.lock().await;
        while tasks.try_join_next().is_some() {}
        tasks.spawn(async move {
            lc.watch_generation(watcher, shutdown).await;
        });
    }

    /// Scans the output for the thread ID and metrics, and feeds every chunk to the log.
    async fn pump_output(
        &self,
        (target, mut scanner, mut occupancy, scan_done): (
            ThreadIdTarget,
            ThreadIdStreamScanner,
            OccupancyFeed,
            watch::Sender<Option<ScanReport>>,
        ),
        capture: &GenerationCapture,
        (mut output, tail): (mpsc::Receiver<OutputChunk>, OutputTailBuffer),
    ) {
        let (mut next_seq, mut skipped) = (0, 0);
        while let Some(chunk) = output.recv().await {
            skipped += chunk.seq.saturating_sub(next_seq);
            next_seq = chunk.seq + 1;
            let captured = scanner
                .push_chunk(chunk.stream, &chunk.bytes, chunk.truncated)
                .map(str::to_owned);
            occupancy.publish(&scanner);
            if let Some(tid) = captured {
                self.persist_generation_thread_id(&target, &tid).await;
            }
            capture.offer(chunk, self.now_ms());
        }
        let dropped_at_end = tail.stats().dropped_chunks > skipped;
        if dropped_at_end {
            scanner.push_chunk(OutputStream::Stdout, &[], true);
        }
        let captured = scanner.finish().map(str::to_owned);
        occupancy.publish(&scanner);
        if let Some(tid) = captured {
            self.persist_generation_thread_id(&target, &tid).await;
        }
        scan_done.send_replace(Some((scanner.metrics(), scanner.activity())));
    }

    /// Ends the generation's log outside the attempt lock, within `lane_log_drain`.
    async fn finish_capture(&self, attempt_id: &str, mut output: WatchedOutput, exited: bool) {
        let deadline = Instant::now() + self.core.config.lane_log_drain;
        let reason = if !exited {
            EndReason::Interrupted
        } else if timeout_at(deadline, output.pump.join_next()).await.is_ok() {
            EndReason::Exited
        } else {
            EndReason::LeftOpen
        };
        output.pump.abort_all();
        let end = CaptureEnd {
            ts_ms: self.now_ms(),
            reason,
            pipe_dropped_bytes: output.tail.stats().dropped_bytes,
        };
        let result = output.capture.finish(end, deadline).await;
        if let Err(error) = self
            .core
            .store
            .finish_generation_capture(attempt_id, output.generation, result)
            .await
        {
            warn!(attempt_id, %error, "failed to record the state of the lane log");
        }
    }

    async fn take_generation(&self, key: &str, watch_gen: u64) -> (Option<GenerationHandle>, bool) {
        let mut map = self.active_lanes.lock().await;
        let Some(st) = map.get_mut(key) else {
            return (None, false);
        };
        let g = if st
            .live
            .as_ref()
            .is_some_and(|g| g.watch_generation == watch_gen)
        {
            st.live.take()
        } else if let Some(pos) = st
            .departing
            .iter()
            .position(|g| g.watch_generation == watch_gen)
        {
            Some(st.departing.remove(pos))
        } else {
            None
        };
        let live_now = st.live.is_some();
        if st.live.is_none() && st.departing.is_empty() {
            map.remove(key);
        }
        (g, live_now)
    }
    async fn watch_generation(&self, watcher: ExitWatcher, shutdown: watch::Receiver<bool>) {
        let (attempt, generation) = (watcher.attempt_key.clone(), watcher.generation);
        let context_rot = self.watch_context_rot(&attempt, generation);
        tokio::join!(context_rot, self.run_exit_watcher(watcher, shutdown));
    }

    async fn run_exit_watcher(
        &self,
        mut watcher: ExitWatcher,
        mut shutdown: watch::Receiver<bool>,
    ) {
        let exit = until_shutdown(&mut shutdown, &mut watcher.exit_rx).await;
        let exited = exit.is_some();
        if let Some(outcome) = exit {
            let outcome = outcome.unwrap_or(LaneExitOutcome::Unknown);
            self.handle_watched_exit(&mut watcher, outcome).await;
        }
        if let Some(output) = watcher.output.take() {
            self.finish_capture(&watcher.attempt_key, output, exited)
                .await;
        }
    }

    async fn handle_watched_exit(&self, watcher: &mut ExitWatcher, outcome: LaneExitOutcome) {
        let exited = (outcome, self.exit_moment());
        let lock = self.attempt_locks.get(watcher.attempt_key.clone());
        let _guard = lock.lock().await;
        if self.confirm_watched_exit(watcher).await.is_none() {
            return;
        }
        let failure = watcher.drain_output().await;
        if let Err(err) = self
            .settle_watched_exit(&watcher.target, watcher.generation, exited, failure)
            .await
        {
            warn!(attempt_id = %watcher.attempt_key, error = %err, "failed to settle watched lane exit");
        }
    }

    async fn confirm_watched_exit(&self, watcher: &ExitWatcher) -> Option<()> {
        let key = &watcher.attempt_key;
        let tracked_cap = self
            .active_lanes
            .lock()
            .await
            .get(key)
            .and_then(|lane| lane.generation(watcher.generation))
            .map(|generation| generation.capability_id);
        let Some(cap) = tracked_cap else {
            self.revoke_all(watcher.target.cap_id).await;
            return None;
        };
        let identity = watcher.identity;
        if let Err(err) = self.stop_one(identity, self.stop_grace()).await {
            warn!(attempt_id = %key, pid = identity.pid, error = %err, "PGID survivor cleanup failed; retaining stop target");
            self.revoke_all(cap.or(watcher.target.cap_id)).await;
            return None;
        }
        Some(())
    }

    async fn collect_exited_generation(
        &self,
        target: &WatchTarget,
        generation: u64,
        (outcome, ended): (LaneExitOutcome, ExitMoment),
    ) -> Option<ExitedGeneration> {
        let attempt_key = target.attempt_id.to_string();
        let (removed, replacement) = self.take_generation(&attempt_key, generation).await;
        let mut removed = removed?;
        let exit = removed
            .exit(&attempt_key, outcome, ended, Instant::now())
            .await;
        let lane = self.core.store.get_lane(&attempt_key).await;
        let unreadable = lane.is_err();
        let lane = lane.inspect_err(|err| warn!(attempt_id = %attempt_key, error = %err, "failed to load lane for exit settlement"))
            .ok().flatten();
        let row_cap = lane
            .as_ref()
            .and_then(|lane| parse_cap(lane.capability_id.as_deref()));
        let departing = removed.phase.is_departing();
        let owned_cap = removed.capability_id.or(target.cap_id);
        let settle_exit = !(unreadable
            || removed.phase == GenerationPhase::DepartingAutoParked
            || departing && (replacement || owned_cap != row_cap));
        let read_result = settle_exit
            && matches!(
                removed.phase,
                GenerationPhase::Live
                    | GenerationPhase::DepartingParked
                    | GenerationPhase::DepartingSuperseded
            );
        let sweep_tmpdirs = !departing || removed.tmpdir.is_some();
        self.revoke_all(if departing {
            owned_cap
        } else {
            owned_cap.or(row_cap)
        })
        .await;
        let result = match removed.tmpdir {
            Some(path) if read_result => self
                .reclaimer
                .reclaim_and_read_file(&path, target.account, FOREMAN_RESULT_FILENAME)
                .await
                .unwrap_or_else(|err| {
                    warn!(path = %path.display(), error = %err, "failed to reclaim workspace and read lane result");
                    LaneResultFile::Invalid(LaneResultFileError::Unreadable)
                }),
            tmpdir => {
                self.reclaim_tmpdir(tmpdir, target.account).await;
                LaneResultFile::Absent
            }
        };
        if sweep_tmpdirs && let Some(lane) = &lane {
            self.sweep_orphaned_lane_tmpdirs(
                lane.workspace_path.as_deref(),
                &attempt_key,
                target.account,
            )
            .await;
        }
        let ended = EndedGenerations {
            leases: removed.port_lease.into_iter().collect(),
            live: exit,
            live_was_parked: removed.phase.is_parked(),
            departed: Vec::new(),
        };
        if !settle_exit {
            self.release_ended(&attempt_key, ended).await;
            return None;
        }
        Some(ExitedGeneration {
            lane,
            departing,
            ended,
            result,
        })
    }

    async fn settle_watched_exit(
        &self,
        target: &WatchTarget,
        generation: u64,
        exited: (LaneExitOutcome, ExitMoment),
        failure: Option<ExitFailure>,
    ) -> ForemandResult<()> {
        let Some(ExitedGeneration {
            lane,
            departing,
            ended,
            result,
        }) = self
            .collect_exited_generation(target, generation, exited)
            .await
        else {
            return Ok(());
        };
        let (outcome, _) = exited;
        let attempt_key = target.attempt_id.to_string();
        self.release_build_slots(&attempt_key).await;
        let lane = self.core.store.get_lane(&attempt_key).await.unwrap_or(lane);
        let now = self.core.clock.now_unix();
        if let Some(lane) = &lane
            && !departing
            && matches!(lane.state, LaneState::Starting | LaneState::Resuming)
        {
            self.settle_interrupted_lane(lane, now, Some(outcome), ended)
                .await?;
            self.settle_exit_after_merge(&attempt_key).await?;
            return Ok(());
        }
        let subject = ExitLane {
            repo: &target.repo,
            issue: target.issue,
            id: target.attempt_id,
            pr: lane.as_ref().and_then(|row| row.pr_number),
            started_at: lane.as_ref().map(|row| row.started_at),
        };
        let raw_cause = watched_exit_cause(outcome, failure);
        let persist = lane
            .as_ref()
            .filter(|row| should_persist_watched_exit(row.state, departing, outcome));
        if let Some(lane) = persist {
            let mark = self
                .exhaustion_mark(&attempt_key, failure, &ended, now)
                .await;
            Box::pin(self.commit_exhausting_exit(
                &subject,
                ExitedLaneRequest {
                    exit: outcome,
                    process_cause: raw_cause,
                    override_exit_cause: None,
                    file: result,
                    allow_handoff: self.core.config.disable_auto_merge,
                    emit_result_notice: true,
                    now,
                },
                ended,
                mark,
            ))
            .await?;
            self.settle_exit_after_merge(&lane.attempt_id).await?;
        } else {
            let read = ReadReport::read(result);
            self.persist_lane_findings(&subject, read.findings(), now)
                .await;
            let resolved = self.resolve_exit(&subject, outcome, &raw_cause, read).await;
            let cause = resolved.exit_cause(raw_cause, self.core.config.disable_auto_merge);
            let (exits, leases) = ended.settled(Some(resolved.telemetry(&subject, &cause)));
            let fallback_notice = resolved.notice_message(subject.issue);
            let event = resolved.event(&subject, outcome, now);
            self.finish_unpersisted_watched_exit(
                (&subject, now, fallback_notice.as_deref()),
                (exits, leases),
                event,
            )
            .await?;
        }
        Ok(())
    }

    async fn exhaustion_mark(
        &self,
        attempt_id: &str,
        failure: Option<ExitFailure>,
        ended: &EndedGenerations,
        now: i64,
    ) -> Option<ExhaustionMark> {
        match failure? {
            ExitFailure::NotLoggedIn { .. } => None,
            ExitFailure::RateLimited { retry_after_secs } => {
                let secs = retry_after_secs.unwrap_or(DEFAULT_RATE_LIMIT_RESET_SECS);
                Some(ExhaustionMark {
                    provider: None,
                    reason: "rate limited (429)",
                    reset_at: Some(now.saturating_add_unsigned(secs)),
                })
            }
            ExitFailure::InsufficientCredits => {
                let last = self.core.store.last_lane_generation(attempt_id).await;
                let last = last.unwrap_or_else(|error| {
                    warn!(attempt_id, %error, "failed to read the provider of an exited lane");
                    None
                });
                let settled = ended.live.as_ref().map(|exit| exit.generation);
                Some(ExhaustionMark {
                    provider: last
                        .filter(|last| Some(last.generation) == settled)
                        .and_then(|last| last.provider)
                        .filter(|provider| !provider.is_empty()),
                    reason: "insufficient credits (402)",
                    reset_at: None,
                })
            }
        }
    }

    async fn finish_unpersisted_watched_exit(
        &self,
        (subject, now, fallback_notice): (&ExitLane<'_>, i64, Option<&str>),
        (exits, leases): (Vec<foreman_store::GenerationExit>, Vec<PortLease>),
        event: foreman_protocol::WatchEvent,
    ) -> ForemandResult<()> {
        let attempt_key = subject.id.to_string();
        self.withdraw_handoffs(subject).await;
        self.persist_lane_result_notice(subject, fallback_notice, now)
            .await;
        self.core
            .commit_event(event, |row, now| async move {
                let result = self
                    .core
                    .store
                    .release_port_lease_with_event(&attempt_key, exits, row, now)
                    .await;
                drop(leases);
                result
            })
            .await?;
        Ok(())
    }

    pub(super) async fn commit_exited_lane(
        &self,
        subject: &ExitLane<'_>,
        req: ExitedLaneRequest,
        ended: EndedGenerations,
    ) -> ForemandResult<LaneRecord> {
        self.commit_exhausting_exit(subject, req, ended, None).await
    }

    async fn commit_exhausting_exit(
        &self,
        subject: &ExitLane<'_>,
        req: ExitedLaneRequest,
        mut ended: EndedGenerations,
        mark: Option<ExhaustionMark>,
    ) -> ForemandResult<LaneRecord> {
        let ExitedLaneRequest {
            exit,
            process_cause,
            override_exit_cause,
            file,
            allow_handoff,
            emit_result_notice,
            now,
        } = req;
        let read = ReadReport::read(file);
        let snapshot = self.prepare_exit_snapshot(subject, allow_handoff).await;
        if emit_result_notice {
            self.persist_lane_findings(subject, read.findings(), now)
                .await;
        }
        let leases = std::mem::take(&mut ended.leases);
        let attempt_id = subject.id.to_string();
        let attempt_uuid = subject.id;
        let pr_only = self.core.config.disable_auto_merge;
        Box::pin(
            self.commit_lane_exit(&attempt_id, leases, move |current, pulls| {
                let live_subject = ExitLane::from_record(current, attempt_uuid);
                let (resolved, pull, ready) = snapshot.resolve(
                    &live_subject,
                    (exit, &process_cause),
                    read,
                    (pulls, pr_only),
                );
                let can_handoff = allow_handoff && ready;
                let exit_cause = override_exit_cause
                    .unwrap_or_else(|| resolved.exit_cause(process_cause, can_handoff));
                let (exits, _) =
                    ended.settled(Some(resolved.telemetry(&live_subject, &exit_cause)));
                let transition = LaneTransition::Exited {
                    exit_cause: Some(exit_cause),
                    ended_at: now,
                    pr_number: resolved.pr(),
                }
                .ending(exits);
                let (notice, handoff_recorded) = build_exit_notice(
                    &live_subject,
                    &resolved,
                    pull.as_ref(),
                    (can_handoff, emit_result_notice, now),
                )?;
                let withdraw_notice_ids = if pr_only && !handoff_recorded {
                    crate::core::pr_only::handoff_notice_ids_for_lane(
                        pulls,
                        live_subject.issue,
                        live_subject.pr,
                    )
                } else {
                    Vec::new()
                };
                let exit_event = resolved.event(&live_subject, exit, now);
                let exit_row = crate::core::build_new_event(&exit_event)?;
                Ok(ExitCommit {
                    transition,
                    notice,
                    withdraw_notice_ids,
                    route_exhaustion: mark.map(|mark| mark.record(current, now)),
                    event: (exit_row, exit_event),
                })
            }),
        )
        .await
    }

    async fn persist_lane_result_notice(
        &self,
        lane: &ExitLane<'_>,
        message: Option<&str>,
        now: i64,
    ) {
        let Some(message) = message else {
            return;
        };
        let notice = lane_result_notice(lane, message, now);
        if let Err(err) = self.core.persist_notice(notice).await {
            warn!(attempt_id = %lane.id, error = %err, "failed to persist lane result notice");
        }
    }

    async fn persist_lane_findings(&self, lane: &ExitLane<'_>, findings: &[String], now: i64) {
        for message in findings {
            let finding = NewFinding {
                repo: lane.repo.to_owned(),
                issue: Some(lane.issue),
                category: "lane".to_owned(),
                message: message.clone(),
                created_at: format_rfc3339_utc(now),
            };
            if let Err(err) = self.core.store.insert_finding_if_unique(finding).await {
                warn!(attempt_id = %lane.id, error = %err, "failed to persist lane finding");
            }
        }
    }

    pub(super) async fn resolve_exit(
        &self,
        lane: &ExitLane<'_>,
        exit: LaneExitOutcome,
        cause: &str,
        read: ReadReport,
    ) -> ResolvedExit {
        let snapshot = self
            .prepare_exit_snapshot(lane, self.core.config.disable_auto_merge)
            .await;
        let pulls = self
            .core
            .store
            .list_pulls(lane.repo, None)
            .await
            .unwrap_or_else(|error| {
                warn!(repo = lane.repo, issue = lane.issue, %error, "could not read linked PR for lane exit");
                Vec::new()
            });
        snapshot
            .resolve(
                lane,
                (exit, cause),
                read,
                (&pulls, self.core.config.disable_auto_merge),
            )
            .0
    }

    /// Resolves exit event/telemetry for a non-binding transition (`Retired` /
    /// `RetiredWithoutProcess`), which never binds a new PR onto an unbound lane or
    /// re-attributes a bound lane to another PR.
    pub(super) async fn resolve_non_binding_exit(
        &self,
        lane: &ExitLane<'_>,
        exit: LaneExitOutcome,
        cause: &str,
    ) -> ResolvedExit {
        let read = ReadReport::read(LaneResultFile::Absent);
        let pull = match lane.pr {
            Some(pr_number) => self
                .core
                .store
                .get_pull(lane.repo, pr_number)
                .await
                .unwrap_or_else(|error| {
                    warn!(repo = lane.repo, issue = lane.issue, pr = pr_number, %error, "could not read bound PR for lane exit");
                    None
                })
                .filter(|pull| {
                    pull.state.eq_ignore_ascii_case("open")
                        || pull.state.eq_ignore_ascii_case("merged")
                }),
            None => None,
        };
        ResolvedExit::resolve(read, exit, cause, pull.as_ref(), false)
    }

    pub(super) async fn withdraw_handoffs(&self, lane: &ExitLane<'_>) {
        let withdrawn = self.core.withdraw_handoffs(lane.repo, lane.issue, lane.pr);
        if let Err(error) = withdrawn.await {
            warn!(attempt_id = %lane.id, %error, "failed to withdraw an earlier hand-back");
        }
    }

    async fn prepare_exit_snapshot(
        &self,
        lane: &ExitLane<'_>,
        allow_handoff: bool,
    ) -> ExitSnapshot {
        let closed = self
            .issue_closed(lane.repo, lane.issue)
            .await
            .unwrap_or(false);
        let merges = self.default_merges(lane.repo).await.unwrap_or_default();
        let repo_rec = if allow_handoff {
            self.core.store.get_repo(lane.repo).await.ok().flatten()
        } else {
            None
        };
        let pulls = self
            .core
            .store
            .list_pulls(lane.repo, None)
            .await
            .unwrap_or_default();
        let observed_bound_head = lane.pr.and_then(|pr_num| {
            pulls
                .iter()
                .find(|p| p.number == pr_num && p.state.eq_ignore_ascii_case("open"))
                .map(|p| p.head_sha.clone())
        });
        let mut corroborated_open_heads = HashMap::new();
        if lane.pr.is_none() {
            let attempt_id = lane.id.to_string();
            for pull in pulls.iter().filter(|p| {
                p.state.eq_ignore_ascii_case("open") && linked_pull(p, lane.issue, None)
            }) {
                if self
                    .core
                    .review_corroborates_attempt(
                        lane.repo,
                        pull.number,
                        &pull.head_sha,
                        &attempt_id,
                    )
                    .await
                    .unwrap_or(false)
                {
                    corroborated_open_heads.insert(pull.number, pull.head_sha.clone());
                }
            }
        }
        ExitSnapshot {
            closed,
            merges,
            repo_rec,
            reviewer_app_id: self.core.reviewer_app_id(),
            observed_bound_head,
            corroborated_open_heads,
        }
    }

    pub async fn stop_lane(
        &self,
        selector: &LaneSelector,
        action: StopAction,
        dry_run: bool,
    ) -> ForemandResult<StopResult> {
        let initial = self.resolve_lane(selector).await?;
        let lock = self.attempt_locks.get(initial.attempt_id.clone());
        let _guard = lock.lock().await;
        let lane = self.require_lane(&initial.attempt_id).await?;
        self.stop_locked_lane(lane, action, dry_run).await
    }

    /// Stops `lane`. The caller holds its attempt lock.
    async fn stop_locked_lane(
        &self,
        lane: LaneRecord,
        action: StopAction,
        dry_run: bool,
    ) -> ForemandResult<StopResult> {
        let mut result = StopResult {
            attempt_id: lane.attempt_id.clone(),
            repo: lane.repo.clone(),
            issue: lane.issue,
            dry_run,
            previous_state: lane.state,
            new_state: lane.state,
            capability_revoked: lane.capability_id.is_some(),
            exit: None,
        };
        if dry_run {
            result.new_state = stop_target_state(&lane);
            return Ok(result);
        }
        let stopped = self
            .teardown_generations(&lane, action, RevokeTiming::BeforeSignal)
            .await?;
        result.exit = stopped.exit;
        result.capability_revoked = stopped.capability_revoked;
        let latest = self
            .core
            .store
            .get_lane(&lane.attempt_id)
            .await?
            .unwrap_or(lane);
        let settled = self
            .settle_stopped_lane(&latest, stopped, StopSettlement::Operator)
            .await;
        result.new_state = match settled {
            Ok(LaneState::Exited) if latest.state != LaneState::Exited => {
                self.settle_exit_after_merge(&latest.attempt_id).await?
            }
            Ok(state) => state,
            Err(ForemandError::Store(foreman_store::StoreError::InvalidLaneTransition {
                from,
                ..
            })) if is_terminal_state(from) => from,
            Err(err) => return Err(err),
        };
        Ok(result)
    }

    /// In PR-only mode, stops each live lane whose pull request is armed on GitHub, in the
    /// background. The next watch tick retries a lane that is busy or could not be stopped.
    pub(crate) async fn halt_armed_lanes(
        self: &Arc<Self>,
        repo: Option<&str>,
    ) -> ForemandResult<()> {
        if !self.core.config.disable_auto_merge {
            return Ok(());
        }
        for lane in self.core.store.list_active_lanes(repo).await? {
            if !self.is_live_on_armed_pull(&lane).await? {
                continue;
            }
            let lock = self.attempt_locks.get(lane.attempt_id.clone());
            let Ok(guard) = lock.try_lock_owned() else {
                continue;
            };
            let lifecycle = Arc::clone(self);
            let mut tasks = self.exit_tasks.lock().await;
            while tasks.try_join_next().is_some() {}
            tasks.spawn(async move {
                let _attempt = guard;
                if let Err(error) = lifecycle.halt_armed_lane(&lane.attempt_id).await {
                    warn!(attempt_id = lane.attempt_id, %error, "failed to stop a lane whose PR is armed");
                }
            });
        }
        Ok(())
    }

    async fn halt_armed_lane(&self, attempt_id: &str) -> ForemandResult<()> {
        let lane = self.require_lane(attempt_id).await?;
        if self.is_live_on_armed_pull(&lane).await? {
            self.stop_locked_lane(lane, self.stop_grace(), false)
                .await?;
        }
        Ok(())
    }

    async fn is_live_on_armed_pull(&self, lane: &LaneRecord) -> ForemandResult<bool> {
        if !lane.state.is_live() {
            return Ok(false);
        }
        let pulls = self.core.store.list_pulls(&lane.repo, Some("open")).await?;
        let admitted = self
            .core
            .refuse_armed_pull(&pulls, lane.issue, lane.pr_number);
        Ok(admitted.is_err())
    }

    /// Retires a lane while holding the attempt lock through process teardown and the state commit.
    pub async fn retire_lane(
        &self,
        attempt_id: &str,
        now: i64,
    ) -> ForemandResult<RetireLaneOutcome> {
        let lock = self.attempt_locks.get(attempt_id.to_owned());
        let _guard = lock.lock().await;
        let lane = self.require_lane(attempt_id).await?;
        if matches!(lane.state, LaneState::Merged | LaneState::Retired) {
            return Ok(RetireLaneOutcome::AlreadyTerminal(lane.state));
        }
        let stopped = self
            .teardown_generations(&lane, self.stop_grace(), RevokeTiming::BeforeSignal)
            .await?;
        let was_active = lane.state.is_live();
        let (event, result) = if was_active && let Ok(id) = Uuid::parse_str(attempt_id) {
            let subject = ExitLane::from_record(&lane, id);
            let exit = stopped.exit.unwrap_or(LaneExitOutcome::Unknown);
            let resolved = self
                .resolve_non_binding_exit(&subject, exit, "stopped")
                .await;
            if !is_unspawned(&lane) {
                self.withdraw_handoffs(&subject).await;
            }
            let result = resolved.telemetry(&subject, "stopped");
            (Some(resolved.event(&subject, exit, now)), Some(result))
        } else {
            (None, None)
        };
        let (exits, leases) = stopped.ended.settled(result);
        match self
            .commit_lane_transition(
                attempt_id,
                LaneTransition::Retired { ended_at: now }.ending(exits),
                event,
                leases,
            )
            .await
        {
            Ok(_) => Ok(RetireLaneOutcome::Retired {
                previous_state: lane.state,
                stopped_active_lane: was_active,
            }),
            Err(ForemandError::Store(foreman_store::StoreError::InvalidLaneTransition {
                from,
                ..
            })) if matches!(from, LaneState::Merged | LaneState::Retired) => {
                Ok(RetireLaneOutcome::AlreadyTerminal(from))
            }
            Err(err) => Err(err),
        }
    }

    pub(super) async fn stop_one(
        &self,
        id: ProcessIdentity,
        action: StopAction,
    ) -> ForemandResult<LaneExitOutcome> {
        match self.runtime.stop(id, action).await {
            Ok(o) => Ok(o),
            Err(RuntimeError::ProcessNotFound { .. } | RuntimeError::PidReused { .. }) => {
                Ok(LaneExitOutcome::Unknown)
            }
            Err(e) => Err(e.into()),
        }
    }

    pub(crate) async fn stop_auto_parked_generation(
        self: &Arc<Self>,
        lane: &LaneRecord,
        process: AutoParkedProcess,
    ) {
        let lc = Arc::clone(self);
        let lane = lane.clone();
        let mut tasks = self.exit_tasks.lock().await;
        while tasks.try_join_next().is_some() {}
        tasks.spawn(async move {
            let id = process.identity;
            if let Err(error) = lc.stop_one(id, lc.stop_grace()).await {
                warn!(attempt_id = lane.attempt_id, pid = id.pid, %error, "auto-parked process stop failed");
            } else if !process.attached {
                lc.reclaim_unattached_auto_park(&lane).await;
            }
        });
    }

    async fn reclaim_unattached_auto_park(&self, lane: &LaneRecord) {
        let key = &lane.attempt_id;
        let lock = self.attempt_locks.get(key.clone());
        let _guard = lock.lock().await;
        self.settle_unwatched_exit(lane).await;
        if let Some(port) = lane.port_base
            && self.core.store.get_lane(key).await.is_ok_and(|row| {
                row.is_some_and(|row| {
                    row.state == LaneState::ParkedArmed && row.capability_id == lane.capability_id
                })
            })
            && let Err(error) = self
                .core
                .store
                .release_departed_generations(key, vec![port], Vec::new())
                .await
        {
            warn!(attempt_id = key, %error, "failed to release auto-parked process port lease");
        }
        self.sweep_orphaned_lane_tmpdirs(lane.workspace_path.as_deref(), key, lane.account)
            .await;
    }

    /// Settles the generation of a stopped process that no watcher was attached to.
    async fn settle_unwatched_exit(&self, lane: &LaneRecord) {
        if let Some(bound) = self.recorded_generation(lane).await {
            let departed = vec![bound.exit(LaneExitOutcome::Unknown, self.exit_moment())];
            let ended = EndedGenerations {
                departed,
                ..EndedGenerations::default()
            };
            self.release_ended(&lane.attempt_id, ended).await;
        }
    }

    pub(super) async fn teardown_generations(
        &self,
        lane: &LaneRecord,
        action: StopAction,
        revoke: RevokeTiming,
    ) -> ForemandResult<StoppedGenerations> {
        self.teardown_lane(lane, Teardown::Normal { action, revoke })
            .await
    }

    async fn teardown_lane(
        &self,
        lane: &LaneRecord,
        teardown: Teardown,
    ) -> ForemandResult<StoppedGenerations> {
        let revoke = teardown.revoke_timing();
        let snap = self.snapshot_targets(lane).await;
        let mut caps = snap.caps;
        let mut capability_revoked = false;
        if revoke == RevokeTiming::BeforeSignal {
            capability_revoked = self.revoke_all(caps.drain()).await;
        }
        let live = snap.live.or_else(|| self.recorded_stop_target(lane));
        let mut progress = StopProgress::default();
        for target in live.into_iter().chain(snap.departing) {
            self.stop_generation(lane, target, teardown, &mut progress)
                .await;
        }
        if progress.first_err.is_some() || progress.survivors_remain {
            self.settle_partial_stop(lane, &mut progress).await;
        } else {
            self.release_build_slots(&lane.attempt_id).await;
            self.sweep_orphaned_lane_tmpdirs(
                lane.workspace_path.as_deref(),
                &lane.attempt_id,
                lane.account,
            )
            .await;
        }
        if revoke == RevokeTiming::AfterSignal
            || (revoke == RevokeTiming::AfterExit && progress.first_err.is_none())
        {
            capability_revoked = self
                .revoke_all(caps.into_iter().filter(|id| {
                    revoke != RevokeTiming::AfterExit || !self.core.is_cap_revoked_locally(*id)
                }))
                .await;
        }
        if let Some(err) = progress.first_err {
            return Err(err);
        }
        Ok(StoppedGenerations {
            exit: progress.primary_exit,
            survivors_remain: progress.survivors_remain,
            capability_revoked,
            ended: progress.ended,
        })
    }

    fn recorded_stop_target(&self, lane: &LaneRecord) -> Option<ProcessTarget> {
        let id = persisted_identity(lane).filter(|_| lane.state.is_live())?;
        self.restore_signal_authority(lane, id);
        Some(ProcessTarget {
            identity: id,
            generation: None,
        })
    }

    pub(super) fn restore_signal_authority(&self, lane: &LaneRecord, id: ProcessIdentity) {
        let authority = self
            .core
            .config
            .lane_identity
            .signal_authority_for(lane.account);
        if let Err(err) = self.runtime.register_signal_authority(id, authority) {
            warn!(attempt_id = %lane.attempt_id, pid = id.pid, error = %err, "signal authority restore failed");
        }
    }

    async fn stop_generation(
        &self,
        lane: &LaneRecord,
        target: ProcessTarget,
        teardown: Teardown,
        progress: &mut StopProgress,
    ) {
        let ProcessTarget {
            identity: id,
            generation,
        } = target;
        let action = teardown.action();
        let stop = self.stop_one(id, action);
        let outcome = match match teardown {
            Teardown::Normal { .. } => stop.await,
            Teardown::Shutdown { deadline, .. } => {
                timeout_at(deadline, stop).await.unwrap_or_else(|_| {
                    Err(ForemandError::TaskJoin(format!(
                        "shutdown stop timed out for process {}",
                        id.pid
                    )))
                })
            }
        } {
            Ok(outcome) => outcome,
            Err(err) => {
                progress.first_err.get_or_insert(err);
                return;
            }
        };
        progress.primary_exit.get_or_insert(outcome);
        if matches!(action, StopAction::Term) && pgid_has_survivors(id) {
            progress.survivors_remain = true;
            return;
        }
        let ended = self.exit_moment();
        let Some(generation) = generation else {
            let bound = self.recorded_generation(lane).await;
            progress.ended.live = bound.map(|bound| bound.exit(outcome, ended));
            return;
        };
        if let (Some(mut removed), _) = self.take_generation(&lane.attempt_id, generation).await {
            let deadline = match teardown {
                Teardown::Normal { .. } => Instant::now() + OUTPUT_DRAIN,
                Teardown::Shutdown { .. } => Instant::now(),
            };
            let exit = removed
                .exit(&lane.attempt_id, outcome, ended, deadline)
                .await;
            if removed.phase.is_departing() {
                progress.ended.departed.extend(exit);
            } else {
                progress.ended.live = exit;
                if teardown.revoke_timing() == RevokeTiming::AfterExit
                    && let Some(cap) = removed.capability_id
                {
                    self.revoke_cap(cap, removed.cap_exp_unix).await;
                }
                progress.stopped_live = Some(outcome);
            }
            progress.ended.leases.extend(removed.port_lease);
            self.reclaim_tmpdir(removed.tmpdir, lane.account).await;
        }
    }

    async fn settle_partial_stop(&self, lane: &LaneRecord, progress: &mut StopProgress) {
        if let Some(outcome) = progress.stopped_live {
            self.release_build_slots(&lane.attempt_id).await;
            let now = self.core.clock.now_unix();
            let ended = std::mem::take(&mut progress.ended);
            if let Err(err) = self
                .settle_interrupted_lane(lane, now, Some(outcome), ended)
                .await
            {
                warn!(attempt_id = %lane.attempt_id, error = %err, "failed to settle live generation after partial stop");
                progress.first_err.get_or_insert(err);
            }
        }
        self.release_ended(&lane.attempt_id, std::mem::take(&mut progress.ended))
            .await;
    }

    async fn settle_stopped_lane(
        &self,
        lane: &LaneRecord,
        stopped: StoppedGenerations,
        mode: StopSettlement,
    ) -> ForemandResult<LaneState> {
        let id = &lane.attempt_id;
        let can_exit = can_transition_lane_state(lane.state, LaneState::Exited);
        let shutdown = matches!(mode, StopSettlement::Shutdown);
        if stopped.survivors_remain || !can_exit || shutdown && !lane.state.is_live() {
            self.release_ended(id, stopped.ended).await;
            if shutdown && !stopped.survivors_remain {
                self.core.store.delete_port_lease_by_attempt(id).await?;
            }
            return Ok(lane.state);
        }
        let now = self.core.clock.now_unix();
        if matches!(lane.state, LaneState::Starting | LaneState::Resuming) && stopped.exit.is_some()
            || !shutdown && lane.state == LaneState::Resuming
        {
            return self
                .settle_interrupted_lane(
                    lane,
                    now,
                    Some(stopped.exit.unwrap_or(LaneExitOutcome::Unknown)),
                    stopped.ended,
                )
                .await;
        }
        let cause = stopped
            .exit
            .map(format_exit_outcome)
            .unwrap_or_else(|| mode.default_cause().to_owned());
        let subject = ExitLane::from_record(lane, parse_attempt_uuid(id)?);
        let exit = stopped.exit.unwrap_or(LaneExitOutcome::Unknown);
        if !shutdown && !is_unspawned(lane) {
            return Box::pin(self.commit_exited_lane(
                &subject,
                ExitedLaneRequest {
                    exit,
                    process_cause: mode.default_cause().to_owned(),
                    override_exit_cause: Some(cause),
                    file: LaneResultFile::Absent,
                    allow_handoff: false,
                    emit_result_notice: false,
                    now,
                },
                stopped.ended,
            ))
            .await
            .map(|row| row.state);
        }
        let resolved = self
            .resolve_non_binding_exit(&subject, exit, mode.default_cause())
            .await;
        let (exits, leases) = stopped
            .ended
            .settled(Some(resolved.telemetry(&subject, &cause)));
        let event = (!shutdown).then(|| resolved.event(&subject, exit, now));
        if !is_unspawned(lane) {
            self.withdraw_handoffs(&subject).await;
        }
        let transition = if is_unspawned(lane) {
            LaneTransition::RetiredWithoutProcess {
                exit_cause: cause,
                ended_at: now,
            }
        } else {
            LaneTransition::Exited {
                exit_cause: Some(cause),
                ended_at: now,
                pr_number: None,
            }
        };
        self.commit_lane_transition(id, transition.ending(exits), event, leases)
            .await
            .map(|row| row.state)
    }

    pub(super) async fn release_build_slots(&self, attempt_id: &str) {
        let _ = self
            .core
            .governor
            .release_slots_for_holder(attempt_id)
            .await;
    }

    /// Leaves surviving lanes recoverable with their process identity and capability intact.
    pub async fn shutdown(&self) -> ForemandResult<()> {
        *self.starts_open.write().await = false;
        self.signal_shutdown();
        let deadline = Instant::now() + SHUTDOWN_DRAIN;
        if self.core.config.stop_running_lanes_on_shutdown {
            tokio::join!(
                self.drain_exit_tasks(deadline),
                self.terminate_all_running_lanes_for_shutdown(deadline)
            );
        } else {
            self.drain_exit_tasks(deadline).await;
        }
        self.persist_interrupted_survivors().await?;
        self.active_lanes.lock().await.clear();
        self.in_flight_attempts.lock().await.clear();
        self.reclaimer.shutdown().await
    }

    async fn drain_exit_tasks(&self, deadline: Instant) {
        let mut tasks = std::mem::take(&mut *self.exit_tasks.lock().await);
        if timeout_at(deadline, async {
            while tasks.join_next().await.is_some() {}
        })
        .await
        .is_err()
        {
            warn!("lane exit watchers exceeded shutdown drain deadline");
        }
    }

    async fn persist_interrupted_survivors(&self) -> ForemandResult<()> {
        let pending: Vec<_> = self
            .active_lanes
            .lock()
            .await
            .iter()
            .filter_map(|(id, state)| {
                let generation = state.live.as_ref()?;
                match generation.phase {
                    GenerationPhase::Interrupted {
                        pending_port_base: Some(base),
                    } => Some((id.clone(), generation.identity, base)),
                    _ => None,
                }
            })
            .collect();
        let mut failure = None;
        for (id, identity, base) in pending {
            let start = i64::try_from(identity.start_time_ns).ok();
            if let Err(err) = self
                .core
                .store
                .record_lane_process(&id, identity.pid, start, base)
                .await
            {
                warn!(attempt_id = %id, pid = identity.pid, error = %err, "cannot persist surviving lane at shutdown");
                failure.get_or_insert(err);
            }
        }
        match failure {
            Some(err) => Err(err.into()),
            None => Ok(()),
        }
    }

    async fn terminate_all_running_lanes_for_shutdown(&self, deadline: Instant) {
        if timeout_at(deadline, self.stop_shutdown_lanes(deadline))
            .await
            .is_err()
        {
            warn!("lane termination exceeded shutdown drain deadline");
        }
    }

    async fn stop_shutdown_lanes(&self, deadline: Instant) {
        let mut ids: HashSet<String> = self.active_lanes.lock().await.keys().cloned().collect();
        if let Ok(rows) = self.core.store.list_active_lanes(None).await {
            ids.extend(
                rows.into_iter()
                    .filter(|row| row.state.is_live())
                    .map(|row| row.attempt_id),
            );
        }
        let stops = ids.into_iter().map(|id| async move {
            if let Err(err) = self.stop_shutdown_lane(&id, deadline).await {
                warn!(attempt_id = id, error = %err, "failed to settle lane during shutdown");
            }
        });
        await_stops(stops).await;
    }

    async fn stop_shutdown_lane(&self, attempt_id: &str, deadline: Instant) -> ForemandResult<()> {
        let lock = self.attempt_locks.get(attempt_id.to_owned());
        let _guard = lock.lock().await;
        let Some(lane) = self.core.store.get_lane(attempt_id).await? else {
            return Ok(());
        };
        let teardown = Teardown::Shutdown {
            grace: self.core.config.default_stop_grace,
            deadline: deadline
                .checked_sub(SHUTDOWN_SETTLEMENT_WINDOW)
                .unwrap_or(deadline),
        };
        let stopped = self.teardown_lane(&lane, teardown).await?;
        self.settle_stopped_lane(&lane, stopped, StopSettlement::Shutdown)
            .await?;
        Ok(())
    }
}

async fn until_shutdown<T>(
    shutdown: &mut watch::Receiver<bool>,
    work: impl Future<Output = T>,
) -> Option<T> {
    tokio::select! {
        biased;
        _ = shutdown.wait_for(|done| *done) => None,
        result = work => Some(result),
    }
}

async fn await_stops(stops: impl Iterator<Item = impl Future<Output = ()>>) {
    let mut stops: Vec<_> = stops.map(Box::pin).collect();
    std::future::poll_fn(|cx| {
        stops.retain_mut(|stop| stop.as_mut().poll(cx).is_pending());
        if stops.is_empty() {
            std::task::Poll::Ready(())
        } else {
            std::task::Poll::Pending
        }
    })
    .await;
}

pub(super) fn is_unspawned(lane: &LaneRecord) -> bool {
    lane.state == LaneState::Starting && !lane.spawn_attempted && lane.pid.is_none()
}

fn stop_target_state(lane: &LaneRecord) -> LaneState {
    if is_unspawned(lane) {
        LaneState::Retired
    } else if lane.state == LaneState::Resuming && lane.pr_number.is_some() {
        LaneState::ParkedArmed
    } else if can_transition_lane_state(lane.state, LaneState::Exited) {
        LaneState::Exited
    } else {
        lane.state
    }
}

fn pgid_has_survivors(id: ProcessIdentity) -> bool {
    i32::try_from(id.pgid).is_ok_and(|pgid| {
        pgid > 1
            && match killpg(Pid::from_raw(pgid), None) {
                Ok(()) => true,
                Err(err @ Errno::EPERM) => !is_exited_group_denial(err, id.pgid),
                Err(_) => false,
            }
    })
}

fn should_persist_watched_exit(
    state: LaneState,
    departing: bool,
    outcome: LaneExitOutcome,
) -> bool {
    can_transition_lane_state(state, LaneState::Exited)
        && !(state == LaneState::ParkedArmed
            && matches!(outcome, LaneExitOutcome::Exited { code: 0 }))
        && !(departing && matches!(state, LaneState::Resuming | LaneState::Running))
}

fn watched_exit_cause(outcome: LaneExitOutcome, failure: Option<ExitFailure>) -> String {
    let cause = format_exit_outcome(outcome);
    match failure {
        Some(ExitFailure::NotLoggedIn {
            attempt_spent: false,
        }) => format!("{NOT_LOGGED_IN_CAUSE}: {cause}"),
        Some(ExitFailure::NotLoggedIn {
            attempt_spent: true,
        }) => format!("{cause}: {NOT_LOGGED_IN_CAUSE}"),
        _ => cause,
    }
}

fn exit_pull(
    lane: &ExitLane<'_>,
    pulls: Vec<PullRecord>,
    issue_closed: bool,
    merges: &DefaultMerges,
) -> Option<PullRecord> {
    let unbound = lane.pr.is_none();
    let settles = |pr: &PullRecord| {
        lane.started_at
            .zip(merges.settling(pr, lane.issue, issue_closed))
            .is_some_and(|(start, at)| at >= start)
    };
    pulls
        .into_iter()
        .filter(|pr| linked_pull(pr, lane.issue, lane.pr))
        .filter(|pr| {
            pr.state.eq_ignore_ascii_case("open")
                || (pr.state.eq_ignore_ascii_case("merged")
                    && (lane.pr == Some(pr.number) || settles(pr)))
        })
        .max_by_key(|pr| {
            (
                lane.pr == Some(pr.number),
                pr.state.eq_ignore_ascii_case("merged") == unbound,
                pr.number,
            )
        })
}

pub(super) struct ExitedLaneRequest {
    pub exit: LaneExitOutcome,
    pub process_cause: String,
    pub override_exit_cause: Option<String>,
    pub file: LaneResultFile,
    pub allow_handoff: bool,
    pub emit_result_notice: bool,
    pub now: i64,
}

struct ExitSnapshot {
    closed: bool,
    merges: DefaultMerges,
    repo_rec: Option<RepoRecord>,
    reviewer_app_id: Option<u64>,
    observed_bound_head: Option<String>,
    corroborated_open_heads: HashMap<u64, String>,
}

impl ExitSnapshot {
    fn select_pull(
        &self,
        lane: &ExitLane<'_>,
        pulls: &[PullRecord],
        reported: Option<u64>,
        pr_only: bool,
    ) -> Result<Option<PullRecord>, Vec<u64>> {
        let mut eligible: Vec<PullRecord> = pulls
            .iter()
            .filter(|pull| {
                if lane.pr.is_some()
                    || !pull.state.eq_ignore_ascii_case("open")
                    || !linked_pull(pull, lane.issue, None)
                {
                    return true;
                }
                self.corroborated_open_heads
                    .get(&pull.number)
                    .is_some_and(|sha| pull.head_sha.eq_ignore_ascii_case(sha))
            })
            .cloned()
            .collect();
        if !pr_only {
            return Ok(exit_pull(lane, eligible, self.closed, &self.merges));
        }
        let owned = match lane.pr {
            Some(recorded) => Ok(Some(recorded)),
            None => infer_pull(&eligible, lane.issue, reported),
        };
        eligible.retain(|pull| {
            !pull.state.eq_ignore_ascii_case("open")
                || owned
                    .as_ref()
                    .is_ok_and(|owned| *owned == Some(pull.number))
        });
        match (exit_pull(lane, eligible, self.closed, &self.merges), owned) {
            (None, Err(candidates)) => Err(candidates),
            (pull, _) => Ok(pull),
        }
    }

    fn resolve(
        &self,
        lane: &ExitLane<'_>,
        (exit, cause): (LaneExitOutcome, &str),
        mut read: ReadReport,
        (pulls, pr_only): (&[PullRecord], bool),
    ) -> (ResolvedExit, Option<PullRecord>, bool) {
        let (pull, disputed) = match self.select_pull(lane, pulls, read.pr(), pr_only) {
            Ok(pull) => (pull, false),
            Err(candidates) => {
                read.dispute_pulls(lane.issue, &candidates);
                (None, true)
            }
        };
        let ready = match (&self.repo_rec, &pull) {
            (Some(repo_rec), Some(pull)) => {
                let head_stable = self
                    .observed_bound_head
                    .as_deref()
                    .is_none_or(|head| pull.head_sha.eq_ignore_ascii_case(head));
                head_stable
                    && crate::core::pr_only::ready_for_founder(repo_rec, pull, self.reviewer_app_id)
            }
            _ => false,
        };
        let mut resolved = ResolvedExit::resolve(read, exit, cause, pull.as_ref(), ready);
        if !disputed
            && lane.pr.is_none()
            && pull.is_none()
            && !self.corroborated_open_heads.is_empty()
        {
            resolved.mark_binding_rejected(exit);
        }
        (resolved, pull, ready)
    }
}

fn build_exit_notice(
    lane: &ExitLane<'_>,
    resolved: &ResolvedExit,
    pull: Option<&PullRecord>,
    (allow_handoff, emit_result_notice, now): (bool, bool, i64),
) -> foreman_store::StoreResult<(Option<ExitNotice>, bool)> {
    if allow_handoff
        && resolved.hands_back()
        && let Some(pull) = pull
    {
        let notice =
            crate::core::pr_only::build_handoff_notice(pull, resolved.notes().as_deref(), now);
        let event = crate::core::notice_event(&notice);
        let row = crate::core::build_new_event(&event)?;
        return Ok((
            Some(ExitNotice {
                notice,
                row,
                event,
                if_absent: true,
            }),
            true,
        ));
    }
    if emit_result_notice && let Some(message) = resolved.notice_message(lane.issue) {
        let notice = lane_result_notice(lane, &message, now);
        let event = crate::core::notice_event(&notice);
        let row = crate::core::build_new_event(&event)?;
        return Ok((
            Some(ExitNotice {
                notice,
                row,
                event,
                if_absent: false,
            }),
            false,
        ));
    }
    Ok((None, false))
}

pub(super) fn format_exit_outcome(outcome: LaneExitOutcome) -> String {
    match outcome {
        LaneExitOutcome::Exited { code } => format!("exited({code})"),
        LaneExitOutcome::Signaled { signal } => format!("signaled({signal})"),
        LaneExitOutcome::Unknown => "unknown".to_owned(),
    }
}

fn lane_result_notice(lane: &ExitLane<'_>, message: &str, now: i64) -> NoticeRecord {
    NoticeRecord {
        notice_id: format!("lane-result:{}", lane.id),
        repo: lane.repo.to_owned(),
        kind: NoticeKind::ActionRequired,
        message: message.to_owned(),
        issue: Some(lane.issue),
        pr: None,
        acknowledged: false,
        created_at: now,
        updated_at: now,
    }
}
