use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use foreman_git::RepoSlug;
use foreman_protocol::observability::GenerationOutcome;
use foreman_protocol::{LaneAccount, LaneExitOutcome, LaneState, WatchEvent};
use foreman_runtime::{PortLease, ProcessIdentity, RuntimeError, StopAction};
use foreman_store::sidecar::MergedPull;
use foreman_store::{
    DepartingProcess, LaneRecord, LaneTransition, PullRecord, can_transition_lane_state,
};
use tokio::sync::oneshot;
use tracing::warn;

use crate::error::ForemandResult;
use crate::harness::{NOT_LOGGED_IN_CAUSE, had_no_login};
use crate::workspace_access::LaneResultFile;

use super::lane_result::ExitLane;
use super::linked_pulls::linked_issues;
use super::resume::parked_event;
use super::supervisor::{
    GenerationAttachment, RevokeTiming, WatchTarget, format_exit_outcome, is_unspawned,
};
use super::telemetry::{BoundGeneration, EndedGenerations, GenerationResult, exit_during_restart};
use super::{
    AutoParkedProcess, GenerationPhase, LaneLifecycle, VerifiedLane, VerifyResult,
    parse_attempt_uuid, parse_cap, persisted_identity,
};

#[derive(Clone, Copy)]
enum TerminalPull<'a> {
    Merged { number: u64, head_sha: &'a str },
    Closed { number: u64, head_sha: &'a str },
}

impl<'a> TerminalPull<'a> {
    fn from_record(pull: &'a PullRecord) -> Option<Self> {
        let number = pull.number;
        let head_sha = &pull.head_sha;
        if pull.state.eq_ignore_ascii_case("merged") {
            Some(Self::Merged { number, head_sha })
        } else if pull.state.eq_ignore_ascii_case("closed") {
            Some(Self::Closed { number, head_sha })
        } else {
            None
        }
    }

    fn number(self) -> u64 {
        match self {
            Self::Merged { number, .. } | Self::Closed { number, .. } => number,
        }
    }

    fn transition(self, lane: &LaneRecord, ended_at: i64) -> Option<LaneTransition> {
        match self {
            Self::Merged { number, .. }
                if can_transition_lane_state(lane.state, LaneState::Merged) =>
            {
                Some(LaneTransition::Merged {
                    pr_number: Some(number),
                    ended_at,
                })
            }
            Self::Closed { .. } if can_transition_lane_state(lane.state, LaneState::Retired) => {
                Some(LaneTransition::Retired { ended_at })
            }
            _ => None,
        }
    }

    fn event(self, lane: &LaneRecord, ts_unix: i64) -> WatchEvent {
        let repo = lane.repo.clone();
        let pr_number = self.number();
        match self {
            Self::Merged { head_sha, .. } => WatchEvent::PrMerged {
                repo,
                issue: Some(lane.issue),
                pr_number,
                merge_sha: (!head_sha.trim().is_empty()).then(|| head_sha.to_owned()),
                ts_unix,
            },
            Self::Closed { head_sha, .. } => WatchEvent::PrClosed {
                repo,
                pr_number,
                head_sha: head_sha.to_owned(),
                ts_unix,
            },
        }
    }
}

enum VerifyScope<'a> {
    Repo {
        pulls: HashMap<u64, &'a PullRecord>,
        issues: HashMap<u64, IssuePulls<'a>>,
    },
    ClosedPr(TerminalPull<'a>),
}

#[derive(Clone, Copy)]
enum VerifyMode {
    Preview,
    Apply,
    ApplyAndPublish,
}

/// Merges into the default branch, which close the issues they name.
pub(super) struct DefaultMerges {
    default_branch: String,
    merged: BTreeMap<u64, MergedPull>,
}

impl DefaultMerges {
    /// When `pr` merged, if GitHub closes `issue` because of it.
    fn closing(&self, pr: &PullRecord, issue: u64) -> Option<i64> {
        let merge = self.merged.get(&pr.number)?;
        (pr.state.eq_ignore_ascii_case("merged")
            && merge.base_ref == self.default_branch
            && pr.closing_issues.contains(&issue))
        .then_some(merge.merged_at)
    }

    /// The time to compare with the start of an unbound lane, if `pr` can settle a lane of the
    /// linked `issue`.
    pub(super) fn settling(&self, pr: &PullRecord, issue: u64, closed: bool) -> Option<i64> {
        if closed {
            pr.state
                .eq_ignore_ascii_case("merged")
                .then_some(pr.updated_at)
        } else {
            self.closing(pr, issue)
        }
    }
}

struct IssuePulls<'a> {
    closed: bool,
    has_open: bool,
    /// Each merge that settles a lane of the issue, after its time.
    merged: Vec<(i64, &'a PullRecord)>,
}

impl<'a> IssuePulls<'a> {
    fn new(closed: bool) -> Self {
        Self {
            closed,
            has_open: false,
            merged: Vec::new(),
        }
    }

    fn merged_since(&self, started_at: i64) -> Option<TerminalPull<'a>> {
        self.merged
            .iter()
            .filter(|(at, _)| *at >= started_at)
            .map(|&(_, pr)| pr)
            .max_by_key(|pr| pr.number)
            .and_then(TerminalPull::from_record)
    }
}

struct LaneVerification<'a> {
    lane: LaneRecord,
    pull: Option<TerminalPull<'a>>,
    transition: Option<LaneTransition>,
    workspace_exists: bool,
}

impl<'a> VerifyScope<'a> {
    fn for_repo(
        pulls: &'a [PullRecord],
        mut issues: HashMap<u64, IssuePulls<'a>>,
        merges: &DefaultMerges,
    ) -> Self {
        if !issues.is_empty() {
            for pr in pulls.iter().filter(|pr| pr.number > 0) {
                let open = pr.state.eq_ignore_ascii_case("open");
                let merged = pr.state.eq_ignore_ascii_case("merged");
                if open || merged {
                    for issue in linked_issues(pr) {
                        if let Some(matches) = issues.get_mut(&issue) {
                            matches.has_open |= open;
                            let merged_at = merges.settling(pr, issue, matches.closed);
                            matches.merged.extend(merged_at.map(|at| (at, pr)));
                        }
                    }
                }
            }
        }
        Self::Repo {
            pulls: pulls.iter().map(|pr| (pr.number, pr)).collect(),
            issues,
        }
    }

    fn transition(
        &self,
        lane: &LaneRecord,
        now: i64,
    ) -> (Option<TerminalPull<'a>>, Option<LaneTransition>) {
        let (pull, retire) = match self {
            Self::Repo { pulls, issues } => {
                let issue = issues.get(&lane.issue);
                let bound = lane
                    .pr_number
                    .and_then(|number| pulls.get(&number).copied());
                let pull = if lane.pr_number.is_some() {
                    bound.and_then(TerminalPull::from_record)
                } else if can_transition_lane_state(lane.state, LaneState::Merged) {
                    issue.and_then(|issue| issue.merged_since(lane.started_at))
                } else {
                    None
                };
                let retire = lane.state == LaneState::Exited
                    && issue.is_some_and(|issue| issue.closed && !issue.has_open)
                    && !bound.is_some_and(|pr| pr.state.eq_ignore_ascii_case("open"));
                (pull, retire)
            }
            Self::ClosedPr(pull) => (
                (lane.pr_number == Some(pull.number())).then_some(*pull),
                false,
            ),
        };
        let transition = pull
            .and_then(|pr| pr.transition(lane, now))
            .or(retire.then_some(LaneTransition::Retired { ended_at: now }));
        (pull, transition)
    }

    fn inspect(
        &self,
        lane: LaneRecord,
        now: i64,
        existing: &HashSet<PathBuf>,
    ) -> Option<LaneVerification<'a>> {
        let (pull, transition) = self.transition(&lane, now);
        let workspace_exists = lane
            .workspace_path
            .as_deref()
            .is_some_and(|path| existing.contains(Path::new(path)));
        let reclaim =
            workspace_exists && matches!(lane.state, LaneState::Merged | LaneState::Retired);
        if transition.is_none() && !reclaim {
            return None;
        }
        Some(LaneVerification {
            lane,
            pull,
            transition,
            workspace_exists,
        })
    }
}

impl LaneLifecycle {
    /// Restores process supervision and port ownership before admitting new lanes.
    pub async fn recover_persisted_lanes(self: &Arc<Self>) -> ForemandResult<usize> {
        let store = &self.core.store;
        store.interrupt_open_captures().await?;
        let mut recovered = 0;
        for (attempt_id, process) in store.list_departing_lane_processes().await? {
            self.recover_departing_process(&attempt_id, process).await?;
        }
        for row in store.list_active_lanes(None).await? {
            if !row.state.is_live() {
                continue;
            }
            let lock = self.attempt_locks.get(row.attempt_id.clone());
            let _guard = lock.lock().await;
            let Some(lane) = store.get_lane(&row.attempt_id).await? else {
                continue;
            };
            if lane.state.is_live() && self.live_phase(&lane.attempt_id).await.is_none() {
                recovered += usize::from(self.recover_lane(lane).await?);
            }
        }
        store.prune_stale_port_leases().await?;
        Ok(recovered)
    }

    async fn recover_departing_process(
        self: &Arc<Self>,
        attempt_id: &str,
        process: DepartingProcess,
    ) -> ForemandResult<()> {
        let lock = self.attempt_locks.get(attempt_id.to_owned());
        let _guard = lock.lock().await;
        let lane = self.require_lane(attempt_id).await?;
        let identity = ProcessIdentity {
            pid: process.pid,
            pgid: process.pid,
            start_time_ns: process.start_time_ns,
        };
        let Some(exit_rx) = self.watch_persisted_process(&lane, identity).await? else {
            let exits = process.generation.map(exit_during_restart);
            self.core
                .store
                .release_departed_generations(
                    attempt_id,
                    vec![process.port_base],
                    exits.into_iter().collect(),
                )
                .await?;
            return Ok(());
        };
        let allocator = self.runtime.port_allocator();
        let slot = allocator
            .config()
            .slot_for_base_port(process.port_base)
            .ok_or_else(|| RuntimeError::InvalidConfig {
                reason: format!(
                    "departing lane {attempt_id} holds port block {} outside the pool",
                    process.port_base
                ),
            })?;
        let port_lease = allocator.reserve_slot(slot)?;
        self.attach_generation(GenerationAttachment {
            target: WatchTarget {
                phase: GenerationPhase::DepartingAutoParked,
                attempt_id: parse_attempt_uuid(attempt_id)?,
                repo: lane.repo.clone(),
                issue: lane.issue,
                account: lane.account,
                cap_id: None,
                cap_exp_unix: None,
            },
            identity,
            port_lease: Some(port_lease),
            tmpdir: None,
            exit_rx,
            bound: process.generation.map(|generation| BoundGeneration {
                generation,
                started: None,
                first_observed_pr_ms: None,
            }),
            output_pump: None,
        })
        .await;
        self.stop_auto_parked_generation(
            &lane,
            AutoParkedProcess {
                identity,
                attached: true,
            },
        )
        .await;
        Ok(())
    }

    async fn recover_lane(self: &Arc<Self>, lane: LaneRecord) -> ForemandResult<bool> {
        let attempt_id = match parse_attempt_uuid(&lane.attempt_id) {
            Ok(id) => id,
            Err(err) => {
                warn!(attempt_id = %lane.attempt_id, error = %err, "skipping persisted lane with invalid UUID");
                return Ok(false);
            }
        };
        let now = self.core.clock.now_unix();
        let Some((identity, exit_rx)) = self.reattach_persisted_process(&lane).await? else {
            self.recover_unattached_lane(lane, now).await;
            return Ok(false);
        };
        let port_lease = self.recover_port_lease(&lane).await?;
        let bound = self.recorded_generation(&lane).await;
        let target = WatchTarget {
            phase: if lane.state == LaneState::Running {
                GenerationPhase::Live
            } else {
                GenerationPhase::Interrupted {
                    pending_port_base: None,
                }
            },
            attempt_id,
            repo: lane.repo,
            issue: lane.issue,
            account: lane.account,
            cap_id: parse_cap(lane.capability_id.as_deref()),
            cap_exp_unix: None,
        };
        self.attach_generation(GenerationAttachment {
            target,
            identity,
            port_lease,
            tmpdir: None,
            exit_rx,
            bound,
            output_pump: None,
        })
        .await;
        Ok(true)
    }

    async fn reattach_persisted_process(
        &self,
        lane: &LaneRecord,
    ) -> ForemandResult<Option<(ProcessIdentity, oneshot::Receiver<LaneExitOutcome>)>> {
        let Some(identity) = persisted_identity(lane) else {
            return Ok(None);
        };
        if lane.state != LaneState::Running && self.kill_unattached_process(lane, identity).await {
            return Ok(None);
        }
        Ok(self
            .watch_persisted_process(lane, identity)
            .await?
            .map(|exit_rx| (identity, exit_rx)))
    }

    async fn watch_persisted_process(
        &self,
        lane: &LaneRecord,
        identity: ProcessIdentity,
    ) -> ForemandResult<Option<oneshot::Receiver<LaneExitOutcome>>> {
        self.restore_signal_authority(lane, identity);
        match self.runtime.watch_existing(identity).await {
            Ok(exit_rx) => Ok(Some(exit_rx)),
            Err(RuntimeError::ProcessNotFound { .. } | RuntimeError::PidReused { .. }) => Ok(None),
            Err(err) => {
                warn!(attempt_id = %lane.attempt_id, pid = identity.pid, error = %err, "failed to reattach lane");
                Err(err.into())
            }
        }
    }

    async fn recover_port_lease(&self, lane: &LaneRecord) -> ForemandResult<Option<PortLease>> {
        let allocator = self.runtime.port_allocator();
        let slot = match lane
            .port_base
            .and_then(|base| allocator.config().slot_for_base_port(base))
        {
            Some(slot) => Some(slot),
            None => {
                self.core
                    .store
                    .port_slot_for_attempt(&lane.attempt_id)
                    .await?
            }
        };
        Ok(slot.and_then(|slot| {
            allocator.reserve_slot(slot)
                .inspect_err(|err| warn!(attempt_id = %lane.attempt_id, slot, error = %err, "failed to re-reserve persisted port slot"))
                .ok()
        }))
    }

    pub(super) async fn kill_unattached_process(
        &self,
        lane: &LaneRecord,
        identity: ProcessIdentity,
    ) -> bool {
        self.restore_signal_authority(lane, identity);
        match self.stop_one(identity, StopAction::Kill).await {
            Ok(_) => true,
            Err(err) => {
                warn!(attempt_id = %lane.attempt_id, pid = identity.pid, error = %err, "failed to kill unattached lane process");
                self.revoke_all(parse_cap(lane.capability_id.as_deref()))
                    .await;
                false
            }
        }
    }

    pub(super) async fn stop_recorded_process(&self, lane: &LaneRecord) -> bool {
        match persisted_identity(lane) {
            Some(identity) => self.kill_unattached_process(lane, identity).await,
            None => true,
        }
    }

    async fn recover_unattached_lane(&self, lane: LaneRecord, now: i64) {
        let _ = self
            .revoke_all(parse_cap(lane.capability_id.as_deref()))
            .await;
        self.release_build_slots(&lane.attempt_id).await;
        self.sweep_orphaned_lane_tmpdirs(
            lane.workspace_path.as_deref(),
            &lane.attempt_id,
            lane.account,
        )
        .await;
        let bound = self.recorded_generation(&lane).await;
        let ended = EndedGenerations {
            live: bound.map(|bound| exit_during_restart(bound.generation)),
            ..EndedGenerations::default()
        };
        if let Err(err) = self.settle_unattached_lane(&lane, now, ended).await {
            warn!(attempt_id = %lane.attempt_id, error = %err, "failed to settle lane during recovery");
        }
    }

    async fn settle_unattached_lane(
        &self,
        lane: &LaneRecord,
        now: i64,
        ended: EndedGenerations,
    ) -> ForemandResult<LaneState> {
        Box::pin(self.settle_interrupted_lane(lane, now, None, ended)).await?;
        self.settle_exit_after_merge(&lane.attempt_id).await
    }

    pub(super) async fn settle_interrupted_lane(
        &self,
        lane: &LaneRecord,
        now: i64,
        outcome: Option<LaneExitOutcome>,
        ended: EndedGenerations,
    ) -> ForemandResult<LaneState> {
        let attempt_uuid = parse_attempt_uuid(&lane.attempt_id)?;
        if lane.state == LaneState::Resuming
            && let Some(pr_number) = lane.pr_number
            && !self.core.config.disable_auto_merge
        {
            let event = parked_event(lane, attempt_uuid, pr_number, now);
            let recorded_port = lane.port_base.filter(|_| lane.pid.is_some());
            let (exits, leases) = ended.settled(None);
            let released_ports = leases.iter().map(PortLease::base_port).chain(recorded_port);
            let transition = self
                .park_transition(&lane.attempt_id, Some(pr_number), now, released_ports)
                .await;
            let updated = self
                .commit_lane_transition(
                    &lane.attempt_id,
                    transition.ending(exits),
                    Some(event),
                    leases,
                )
                .await?;
            return Ok(updated.state);
        }
        if lane.state == LaneState::Starting
            && let Some(ws) = lane.workspace_path.as_deref()
        {
            self.try_reclaim_workspace(Path::new(ws), lane.account)
                .await;
        }
        let raw_cause = interrupted_exit_cause(lane, outcome);
        let subject = ExitLane::from_record(lane, attempt_uuid);
        let exit = outcome.unwrap_or(LaneExitOutcome::Unknown);
        let resolved = self
            .resolve_exit(&subject, exit, &raw_cause, LaneResultFile::Absent)
            .await;
        let (exits, leases) = ended.settled(Some(resolved.telemetry(&subject, &raw_cause)));
        if is_unspawned(lane) {
            let tr = LaneTransition::RetiredWithoutProcess {
                ended_at: now,
                exit_cause: raw_cause,
            };
            let event = resolved.event(&subject, exit, now);
            let updated = self
                .commit_lane_transition(&lane.attempt_id, tr.ending(exits), Some(event), leases)
                .await?;
            return Ok(updated.state);
        }
        let inferred = resolved.inferred_hand_back();
        let handoff_fallback = resolved.exit_cause(raw_cause.clone(), false);
        let handoff = self
            .prepare_exit_handoff(&subject, &resolved, (handoff_fallback, None, now))
            .await;
        if handoff.is_none() {
            self.withdraw_handoffs(&subject).await;
        }
        let tr = super::supervisor::exited_transition(super::supervisor::ExitTransitionSpec {
            exit_cause: Some(
                resolved.exit_cause(raw_cause.clone(), self.core.config.disable_auto_merge),
            ),
            rejected_exit_cause: Some(raw_cause),
            ended_at: now,
            recorded_pr: lane.pr_number,
            resolved_pr: resolved.pr(),
            open_pr_head: resolved.open_pr_head(),
        });
        let attempted_handoff = handoff.is_some();
        let event = resolved.event(&subject, exit, now);
        let (updated, handoff_recorded) = Box::pin(self.commit_exit_transition(
            &lane.attempt_id,
            tr.ending(exits),
            handoff,
            (event, inferred, leases),
        ))
        .await?;
        if attempted_handoff && !handoff_recorded {
            self.withdraw_handoffs(&subject).await;
        }
        Ok(updated.state)
    }
    pub async fn verify_repo(&self, repo: &str, dry_run: bool) -> ForemandResult<VerifyResult> {
        let slug = RepoSlug::parse(repo)?.canonical();
        let repo = slug.as_str();
        if dry_run {
            return self.verify_repo_inner(repo, VerifyMode::Preview).await;
        }
        let lock = self.core.repo_sync_lock(repo);
        let _guard = lock.lock().await;
        self.verify_repo_inner(repo, VerifyMode::ApplyAndPublish)
            .await
    }

    pub(crate) async fn verify_ingested_pulls(&self, repo: &str) -> ForemandResult<VerifyResult> {
        self.verify_repo_inner(repo, VerifyMode::Apply).await
    }

    async fn verify_repo_inner(
        &self,
        repo: &str,
        mode: VerifyMode,
    ) -> ForemandResult<VerifyResult> {
        let merges = self.default_merges(repo).await?;
        let rows = self.core.list_all_lanes_for_repo(repo).await?;
        let unsettled: HashSet<_> = rows
            .iter()
            .filter(|lane| !matches!(lane.state, LaneState::Merged | LaneState::Retired))
            .map(|lane| lane.issue)
            .collect();
        let mut issues = HashMap::new();
        for issue in unsettled {
            let closed = self.issue_closed(repo, issue).await?;
            issues.insert(issue, IssuePulls::new(closed));
        }
        let pulls = self.core.store.list_pulls(repo, None).await?;
        let mode = if matches!(mode, VerifyMode::ApplyAndPublish)
            && self.core.store.has_repo_watch_state(repo).await?
        {
            VerifyMode::Apply
        } else {
            mode
        };
        let scope = VerifyScope::for_repo(&pulls, issues, &merges);
        let now = self.core.clock.now_unix();
        let candidates: Vec<(PathBuf, LaneAccount)> = rows
            .iter()
            .filter(|lane| {
                matches!(lane.state, LaneState::Merged | LaneState::Retired)
                    || scope.transition(lane, now).1.is_some()
            })
            .filter_map(|lane| Some((PathBuf::from(lane.workspace_path.as_deref()?), lane.account)))
            .collect();
        let existing = self.reclaimer.existing_workspaces(&candidates).await;
        let verified = self.verify_lanes(rows, scope, &existing, mode).await?;
        Ok(VerifyResult {
            repo: repo.to_owned(),
            dry_run: matches!(mode, VerifyMode::Preview),
            verified,
        })
    }

    pub(super) async fn default_merges(&self, repo: &str) -> ForemandResult<DefaultMerges> {
        Ok(DefaultMerges {
            default_branch: self.load_repo(repo).await?.default_branch,
            merged: self.core.store.merged_pulls(repo).await?,
        })
    }

    pub(super) async fn issue_closed(&self, repo: &str, issue: u64) -> ForemandResult<bool> {
        let issue = self.core.store.get_issue(repo, issue).await?;
        Ok(issue.is_some_and(|row| row.state.eq_ignore_ascii_case("closed")))
    }

    /// Settles an exited lane as merged if its recorded pull request has merged. An exit records
    /// only a merge that settles the lane. The caller holds the attempt lock.
    pub(super) async fn settle_exit_after_merge(
        &self,
        attempt_id: &str,
    ) -> ForemandResult<LaneState> {
        let lane = self.require_lane(attempt_id).await?;
        let Some(number) = lane.pr_number.filter(|_| lane.state == LaneState::Exited) else {
            return Ok(lane.state);
        };
        let Some(pr) = self.core.store.get_pull(&lane.repo, number).await? else {
            return Ok(lane.state);
        };
        let Some(pull @ TerminalPull::Merged { .. }) = TerminalPull::from_record(&pr) else {
            return Ok(lane.state);
        };
        let now = self.core.clock.now_unix();
        let check = LaneVerification {
            transition: pull.transition(&lane, now),
            workspace_exists: lane.workspace_path.is_some(),
            pull: Some(pull),
            lane,
        };
        let settled = self.apply_verification(check, false, now, None).await?;
        Ok(settled.new_state)
    }

    /// Retires lanes bound to a closed, unmerged pull request observed by ingress.
    pub(crate) async fn retire_closed_pr_lanes(
        &self,
        repo: &str,
        pr_number: u64,
        head_sha: &str,
    ) -> ForemandResult<Vec<VerifiedLane>> {
        let mut rows = self.core.list_all_lanes_for_repo(repo).await?;
        rows.retain(|lane| lane.pr_number == Some(pr_number));
        let scope = VerifyScope::ClosedPr(TerminalPull::Closed {
            number: pr_number,
            head_sha,
        });
        self.verify_lanes(rows, scope, &HashSet::new(), VerifyMode::Apply)
            .await
    }

    async fn verify_lanes(
        &self,
        rows: Vec<LaneRecord>,
        scope: VerifyScope<'_>,
        existing: &HashSet<PathBuf>,
        mode: VerifyMode,
    ) -> ForemandResult<Vec<VerifiedLane>> {
        let now = self.core.clock.now_unix();
        let mut verified = Vec::new();
        let dry_run = matches!(mode, VerifyMode::Preview);
        let mut emitted = matches!(mode, VerifyMode::ApplyAndPublish).then(HashSet::new);
        for row in rows {
            let lock = self.attempt_locks.get(row.attempt_id.clone());
            let _guard = lock.lock().await;
            let Some(lane) = self.core.store.get_lane(&row.attempt_id).await? else {
                continue;
            };
            if let VerifyScope::Repo { pulls, .. } = &scope
                && let Some(pr) = lane.pr_number
                && lane.pr_number != row.pr_number
                && !pulls
                    .get(&pr)
                    .is_some_and(|pr| pr.state.eq_ignore_ascii_case("merged"))
            {
                continue;
            }
            let Some(check) = scope.inspect(lane, now, existing) else {
                continue;
            };
            verified.push(
                self.apply_verification(check, dry_run, now, emitted.as_mut())
                    .await?,
            );
        }
        Ok(verified)
    }

    async fn apply_verification(
        &self,
        check: LaneVerification<'_>,
        dry_run: bool,
        now: i64,
        emitted: Option<&mut HashSet<u64>>,
    ) -> ForemandResult<VerifiedLane> {
        let LaneVerification {
            lane,
            pull,
            transition,
            workspace_exists,
        } = check;
        let mut result = VerifiedLane {
            attempt_id: lane.attempt_id.clone(),
            issue: lane.issue,
            pr_number: pull.map(TerminalPull::number).or(lane.pr_number),
            previous_state: lane.state,
            new_state: transition
                .as_ref()
                .map_or(lane.state, LaneTransition::target_state),
            workspace_reclaimed: workspace_exists,
            capability_revoked: lane.capability_id.is_some(),
        };
        if dry_run {
            return Ok(result);
        }
        let stopped = self
            .teardown_generations(&lane, self.stop_grace(), RevokeTiming::AfterSignal)
            .await?;
        result.capability_revoked = stopped.capability_revoked;
        if let Some(transition) = transition {
            let outcome = match pull {
                Some(TerminalPull::Merged { .. }) => GenerationOutcome::Completed,
                _ => GenerationOutcome::Stopped,
            };
            let (exits, leases) = stopped.ended.settled(Some(GenerationResult {
                outcome: Some(outcome),
                exit_cause: "stopped".to_owned(),
                rounds_reported: None,
                followups_count: None,
                found_pr: lane.pr_number.is_none() && pull.is_some(),
            }));
            let event = pull
                .zip(emitted)
                .and_then(|(pr, seen)| seen.insert(pr.number()).then_some(pr))
                .map(|pr| pr.event(&lane, now));
            result.new_state = self
                .commit_lane_transition(&lane.attempt_id, transition.ending(exits), event, leases)
                .await?
                .state;
        } else {
            self.release_ended(&lane.attempt_id, stopped.ended).await;
            self.core
                .store
                .delete_port_lease_by_attempt(&lane.attempt_id)
                .await?;
        }
        result.workspace_reclaimed = match lane.workspace_path.as_deref() {
            Some(path) => {
                self.try_reclaim_workspace(Path::new(path), lane.account)
                    .await
            }
            None => false,
        };
        Ok(result)
    }
}

fn interrupted_exit_cause(lane: &LaneRecord, outcome: Option<LaneExitOutcome>) -> String {
    if is_unspawned(lane) {
        return "daemon_restart_before_spawn".to_owned();
    }
    let cause = match outcome {
        Some(exit) => format_exit_outcome(exit),
        None if lane.state == LaneState::Running && persisted_identity(lane).is_some() => {
            "exited_during_restart".into()
        }
        None => "daemon_restart_before_running".into(),
    };
    if had_no_login(lane.exit_cause.as_deref()) {
        format!("{NOT_LOGGED_IN_CAUSE}: {cause}")
    } else {
        cause
    }
}
