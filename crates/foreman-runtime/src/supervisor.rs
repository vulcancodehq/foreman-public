//! Platform-dispatched kernel process supervisor and verified process-group stopping.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use foreman_protocol::LaneExitOutcome;
use tokio::sync::oneshot;
use tokio::time::Instant;

use crate::error::RuntimeError;
use crate::lock_unpoisoned;
use crate::process::{
    list_live_pgid_members, signal_verified_survivor, signal_with_authority,
    verify_process_identity, verify_process_in_pgid,
};
use crate::runtime::{ProcessIdentity, SignalAuthority, StopAction};

#[cfg(not(target_os = "macos"))]
use crate::linux::wait::LinuxWaitSupervisor;
#[cfg(target_os = "macos")]
use crate::macos::kqueue::KqueueSupervisor;

const MAX_SURVIVOR_KILL_ROUNDS: usize = 8;
const MAX_RETAINED_EXITED_LANES: usize = 512;

pub(crate) type OwnedExitCallback =
    Arc<dyn Fn(ProcessIdentity, LaneExitOutcome, Vec<ProcessIdentity>) + Send + Sync>;

#[derive(Debug, Clone)]
struct ExitedLaneRecord {
    outcome: LaneExitOutcome,
    survivors: Vec<ProcessIdentity>,
    authority: SignalAuthority,
}

enum SurvivorCleanup {
    /// Leader exited after `SIGTERM`; keep retained record if survivors remain live.
    PreserveIfLive,
    /// Immediately escalate `SIGKILL` across all verified live survivors.
    KillNow,
    /// Optionally send `signal` (or expand already-signaled survivors when `None`), wait until
    /// optional `deadline`, and optionally escalate `SIGKILL` to remaining survivors.
    Wait {
        signal: Option<i32>,
        deadline: Option<Instant>,
        kill_after: bool,
    },
}

/// Platform-native kernel process exit supervisor.
///
/// Uses `kqueue(2)` (`EVFILT_PROC` + `NOTE_EXIT | NOTE_EXITSTATUS`) on macOS and
/// `pidfd_open(2)` + non-blocking `waitid(WEXITED | WNOWAIT | WNOHANG)` on Linux.
pub struct ProcessSupervisor {
    #[cfg(target_os = "macos")]
    inner: KqueueSupervisor,
    #[cfg(not(target_os = "macos"))]
    inner: LinuxWaitSupervisor,
    signal_authorities: Arc<Mutex<HashMap<ProcessIdentity, SignalAuthority>>>,
    owned_identities: Arc<Mutex<HashSet<ProcessIdentity>>>,
    exited_lanes: Arc<Mutex<VecDeque<(ProcessIdentity, ExitedLaneRecord)>>>,
}

impl ProcessSupervisor {
    /// Initializes the platform kernel process supervisor.
    pub fn new() -> Result<Self, RuntimeError> {
        #[cfg(target_os = "macos")]
        let inner = KqueueSupervisor::new()?;
        #[cfg(not(target_os = "macos"))]
        let inner = LinuxWaitSupervisor::new()?;
        Ok(Self {
            inner,
            signal_authorities: Arc::new(Mutex::new(HashMap::new())),
            owned_identities: Arc::new(Mutex::new(HashSet::new())),
            exited_lanes: Arc::new(Mutex::new(VecDeque::new())),
        })
    }

    /// Registers a newly spawned direct child process so pre-reap PGID survivors are
    /// captured while the zombie holds the PGID and the child is reaped via `waitpid(2)`.
    pub fn register_owned(
        &self,
        identity: ProcessIdentity,
    ) -> Result<oneshot::Receiver<LaneExitOutcome>, RuntimeError> {
        let authorities = Arc::clone(&self.signal_authorities);
        let owned = Arc::clone(&self.owned_identities);
        let exited = Arc::clone(&self.exited_lanes);
        lock_unpoisoned(&owned).insert(identity);
        let on_exit = Arc::new(
            move |leader: ProcessIdentity,
                  outcome: LaneExitOutcome,
                  survivors: Vec<ProcessIdentity>| {
                lock_unpoisoned(&owned).remove(&leader);
                let authority = lock_unpoisoned(&authorities)
                    .remove(&leader)
                    .unwrap_or(SignalAuthority::Direct);
                if !survivors.is_empty() {
                    record_exited_lane(
                        &exited,
                        leader,
                        ExitedLaneRecord {
                            outcome,
                            survivors,
                            authority,
                        },
                    );
                }
            },
        );
        match self.inner.register_owned(identity, on_exit) {
            Ok(rx) => Ok(rx),
            Err(err) => {
                lock_unpoisoned(&self.owned_identities).remove(&identity);
                Err(err)
            }
        }
    }

    /// Validates and associates a [`SignalAuthority`] with `identity`, refusing to overwrite
    /// an active owned lane's authority.
    pub fn register_signal_authority(
        &self,
        identity: ProcessIdentity,
        authority: SignalAuthority,
    ) -> Result<(), RuntimeError> {
        authority.validate()?;
        if lock_unpoisoned(&self.owned_identities).contains(&identity) {
            return Err(RuntimeError::InvalidConfig {
                reason: format!(
                    "refusing to overwrite signal authority for active owned lane pid {}",
                    identity.pid
                ),
            });
        }
        let mut guard = lock_unpoisoned(&self.signal_authorities);
        if authority == SignalAuthority::Direct {
            guard.remove(&identity);
        } else {
            guard.insert(identity, authority);
        }
        Ok(())
    }

    /// Returns the registered [`SignalAuthority`] for `identity`, falling back to any
    /// retained `ExitedLaneRecord` before defaulting to [`SignalAuthority::Direct`].
    pub fn signal_authority_for(&self, identity: ProcessIdentity) -> SignalAuthority {
        if let Some(auth) = lock_unpoisoned(&self.signal_authorities)
            .get(&identity)
            .cloned()
        {
            return auth;
        }
        self.peek_exited_record(identity)
            .map(|record| record.authority)
            .unwrap_or(SignalAuthority::Direct)
    }

    fn clear_retained_state(&self, identity: ProcessIdentity) {
        self.remove_exited_record(identity);
        lock_unpoisoned(&self.signal_authorities).remove(&identity);
    }

    fn peek_exited_record(&self, identity: ProcessIdentity) -> Option<ExitedLaneRecord> {
        lock_unpoisoned(&self.exited_lanes)
            .iter()
            .find(|(id, _)| *id == identity)
            .map(|(_, record)| record.clone())
    }

    fn remove_exited_record(&self, identity: ProcessIdentity) {
        let mut guard = lock_unpoisoned(&self.exited_lanes);
        if let Some(pos) = guard.iter().position(|(id, _)| *id == identity) {
            guard.remove(pos);
        }
    }

    /// Verifies `identity` (or matches an active owned registration) and returns a oneshot
    /// receiver that resolves when the process exits. Cleans up external `signal_authorities`
    /// entries when an external watch fails (`ProcessNotFound` / `PidReused`) or resolves.
    pub fn watch_existing(
        &self,
        identity: ProcessIdentity,
    ) -> Result<oneshot::Receiver<LaneExitOutcome>, RuntimeError> {
        let is_owned = lock_unpoisoned(&self.owned_identities).contains(&identity);
        match self.inner.watch_existing(identity) {
            Ok(rx) if is_owned => Ok(rx),
            Ok(rx) => {
                let authorities = Arc::clone(&self.signal_authorities);
                let owned = Arc::clone(&self.owned_identities);
                let (tx, wrapped_rx) = oneshot::channel();
                tokio::spawn(async move {
                    let res = rx.await;
                    if !lock_unpoisoned(&owned).contains(&identity) {
                        lock_unpoisoned(&authorities).remove(&identity);
                    }
                    if let Ok(outcome) = res {
                        let _ = tx.send(outcome);
                    }
                });
                Ok(wrapped_rx)
            }
            Err(err) => {
                if !is_owned
                    && matches!(
                        err,
                        RuntimeError::ProcessNotFound { .. } | RuntimeError::PidReused { .. }
                    )
                    && self.peek_exited_record(identity).is_none()
                {
                    lock_unpoisoned(&self.signal_authorities).remove(&identity);
                }
                Err(err)
            }
        }
    }

    /// Returns the number of currently supervised process entries.
    pub fn watched_count(&self) -> usize {
        self.inner.watched_count()
    }

    /// Verifies `identity`, subscribes to exit notifications, delivers signals according to
    /// `action` (using the lane's [`SignalAuthority`]), and ensures verified surviving
    /// process-group members are cleaned up without ever adopting processes from a reused PGID.
    pub async fn stop_verified(
        &self,
        identity: ProcessIdentity,
        action: StopAction,
    ) -> Result<LaneExitOutcome, RuntimeError> {
        let mut exit_rx = match self.watch_existing(identity) {
            Ok(rx) => rx,
            Err(RuntimeError::ProcessNotFound { .. }) => {
                // Leader already exited before `stop()` was called; non-destructively peek
                // retained pre-reap PGID survivors and remove the record ONLY after cleanup succeeds.
                if let Some(record) = self.peek_exited_record(identity) {
                    return self.stop_retained_survivors(identity, record, action).await;
                }
                return Err(RuntimeError::ProcessNotFound { pid: identity.pid });
            }
            Err(err) => return Err(err),
        };

        let mut authority = self.signal_authority_for(identity);

        // Sandwich-verified initial survivor snapshot while the leader is proven in `identity.pgid`.
        let mut known_survivors = Vec::new();
        sandwich_expand_pgid_async(&mut known_survivors, identity, &[identity]).await?;

        let (leader_outcome, cleanup) = match action {
            StopAction::Term => {
                send_group_signal_or_allow_exited(identity, libc::SIGTERM, &authority).await?;
                (
                    exit_rx.await.unwrap_or(LaneExitOutcome::Unknown),
                    SurvivorCleanup::PreserveIfLive,
                )
            }
            StopAction::Kill => {
                send_group_signal_or_allow_exited(identity, libc::SIGKILL, &authority).await?;
                (
                    exit_rx.await.unwrap_or(LaneExitOutcome::Unknown),
                    SurvivorCleanup::KillNow,
                )
            }
            StopAction::TermThenKill { grace } => {
                let deadline = Instant::now() + grace;
                send_group_signal_or_allow_exited(identity, libc::SIGTERM, &authority).await?;
                match tokio::time::timeout_at(deadline, &mut exit_rx).await {
                    Ok(res) => (
                        res.unwrap_or(LaneExitOutcome::Unknown),
                        SurvivorCleanup::Wait {
                            signal: None,
                            deadline: Some(deadline),
                            kill_after: true,
                        },
                    ),
                    Err(_elapsed) => {
                        match verify_process_identity(identity) {
                            Ok(()) => {
                                let _ = sandwich_expand_pgid_async(
                                    &mut known_survivors,
                                    identity,
                                    &[identity],
                                )
                                .await;
                                send_group_signal_or_allow_exited(
                                    identity,
                                    libc::SIGKILL,
                                    &authority,
                                )
                                .await?;
                            }
                            Err(RuntimeError::ProcessNotFound { .. }) => {}
                            Err(err) => return Err(err),
                        }
                        (
                            exit_rx.await.unwrap_or(LaneExitOutcome::Unknown),
                            SurvivorCleanup::KillNow,
                        )
                    }
                }
            }
        };

        self.merge_pre_reap_survivors(identity, &mut known_survivors, &mut authority);
        self.finish_survivors(identity, &mut known_survivors, &authority, cleanup)
            .await?;
        Ok(leader_outcome)
    }

    async fn stop_retained_survivors(
        &self,
        leader: ProcessIdentity,
        record: ExitedLaneRecord,
        action: StopAction,
    ) -> Result<LaneExitOutcome, RuntimeError> {
        let mut known_survivors = live_verified_subset(&record.survivors);
        if !known_survivors.is_empty() {
            let anchors = known_survivors.clone();
            let _ = sandwich_expand_pgid_async(&mut known_survivors, leader, &anchors).await;
        }
        let cleanup = match action {
            StopAction::Term => SurvivorCleanup::Wait {
                signal: Some(libc::SIGTERM),
                deadline: None,
                kill_after: false,
            },
            StopAction::Kill => SurvivorCleanup::KillNow,
            StopAction::TermThenKill { grace } => SurvivorCleanup::Wait {
                signal: Some(libc::SIGTERM),
                deadline: Some(Instant::now() + grace),
                kill_after: true,
            },
        };
        self.finish_survivors(leader, &mut known_survivors, &record.authority, cleanup)
            .await?;
        Ok(record.outcome)
    }

    async fn finish_survivors(
        &self,
        leader: ProcessIdentity,
        known_survivors: &mut Vec<ProcessIdentity>,
        authority: &SignalAuthority,
        cleanup: SurvivorCleanup,
    ) -> Result<(), RuntimeError> {
        match cleanup {
            SurvivorCleanup::PreserveIfLive => {}
            SurvivorCleanup::KillNow => {
                self.kill_verified_survivors(known_survivors, leader, authority)
                    .await?;
            }
            SurvivorCleanup::Wait {
                signal,
                deadline,
                kill_after,
            } => {
                let targets = if signal.is_none() {
                    let live = live_verified_subset(known_survivors);
                    if live.is_empty() {
                        Vec::new()
                    } else {
                        let _ = sandwich_expand_pgid_async(known_survivors, leader, &live).await;
                        live_verified_subset(known_survivors)
                    }
                } else {
                    known_survivors.clone()
                };
                if !targets.is_empty() {
                    let watchers = self
                        .subscribe_survivors(&targets, signal, authority)
                        .await?;
                    await_watchers(watchers, deadline).await;
                    if kill_after {
                        self.kill_verified_survivors(known_survivors, leader, authority)
                            .await?;
                    }
                }
            }
        }

        // Remove retained record ONLY after all verified survivors are confirmed gone so a
        // follow-up `stop(Kill)` after `stop(Term)` can still clean up surviving descendants.
        if live_verified_subset(known_survivors).is_empty() {
            self.clear_retained_state(leader);
        }
        Ok(())
    }

    fn merge_pre_reap_survivors(
        &self,
        leader: ProcessIdentity,
        known_survivors: &mut Vec<ProcessIdentity>,
        authority: &mut SignalAuthority,
    ) {
        if let Some(record) = self.peek_exited_record(leader) {
            for survivor in record.survivors {
                if survivor.pid != leader.pid && !known_survivors.contains(&survivor) {
                    known_survivors.push(survivor);
                }
            }
            if *authority == SignalAuthority::Direct && record.authority != SignalAuthority::Direct
            {
                *authority = record.authority;
            }
        }
    }

    async fn subscribe_survivors(
        &self,
        survivors: &[ProcessIdentity],
        signal: Option<i32>,
        authority: &SignalAuthority,
    ) -> Result<Vec<oneshot::Receiver<LaneExitOutcome>>, RuntimeError> {
        let mut watchers = Vec::with_capacity(survivors.len());
        for &survivor in survivors {
            match self.watch_existing(survivor) {
                Ok(rx) => {
                    if let Some(sig) = signal {
                        match signal_verified_survivor(survivor, sig, authority).await {
                            Ok(())
                            | Err(RuntimeError::ProcessNotFound { .. })
                            | Err(RuntimeError::PidReused { .. }) => {}
                            Err(err) => return Err(err),
                        }
                    }
                    watchers.push(rx);
                }
                Err(RuntimeError::ProcessNotFound { .. }) | Err(RuntimeError::PidReused { .. }) => {
                }
                Err(err) => return Err(err),
            }
        }
        Ok(watchers)
    }

    async fn kill_verified_survivors(
        &self,
        known_survivors: &mut Vec<ProcessIdentity>,
        leader: ProcessIdentity,
        authority: &SignalAuthority,
    ) -> Result<(), RuntimeError> {
        for _ in 0..MAX_SURVIVOR_KILL_ROUNDS {
            let live = live_verified_subset(known_survivors);
            if live.is_empty() {
                return Ok(());
            }
            // Only expand to newly forked descendants if at least one proven survivor still
            // belongs to `leader.pgid` AFTER the scan completes.
            let _ = sandwich_expand_pgid_async(known_survivors, leader, &live).await;
            let to_kill = live_verified_subset(known_survivors);
            if to_kill.is_empty() {
                return Ok(());
            }

            let watchers = self
                .subscribe_survivors(&to_kill, Some(libc::SIGKILL), authority)
                .await?;
            await_watchers(watchers, None).await;
            *known_survivors = live_verified_subset(known_survivors);
        }
        Ok(())
    }
}

async fn await_watchers(
    watchers: Vec<oneshot::Receiver<LaneExitOutcome>>,
    deadline: Option<Instant>,
) {
    let wait_all = async {
        for rx in watchers {
            let _ = rx.await;
        }
    };
    match deadline {
        Some(d) => {
            let _ = tokio::time::timeout_at(d, wait_all).await;
        }
        None => wait_all.await,
    }
}

fn record_exited_lane(
    exited: &Mutex<VecDeque<(ProcessIdentity, ExitedLaneRecord)>>,
    leader: ProcessIdentity,
    record: ExitedLaneRecord,
) {
    let mut guard = lock_unpoisoned(exited);
    guard.retain(|(id, _)| *id != leader);
    if guard.len() >= MAX_RETAINED_EXITED_LANES {
        guard.retain(|(_, rec)| !live_verified_subset(&rec.survivors).is_empty());
        while guard.len() >= MAX_RETAINED_EXITED_LANES {
            guard.pop_front();
        }
    }
    guard.push_back((leader, record));
}

fn live_verified_subset(identities: &[ProcessIdentity]) -> Vec<ProcessIdentity> {
    identities
        .iter()
        .copied()
        .filter(|id| verify_process_identity(*id).is_ok())
        .collect()
}

async fn sandwich_expand_pgid_async(
    known: &mut Vec<ProcessIdentity>,
    leader: ProcessIdentity,
    anchors: &[ProcessIdentity],
) -> Result<(), RuntimeError> {
    if anchors.is_empty() {
        return Ok(());
    }
    let anchors_owned = anchors.to_vec();
    let mut known_owned = std::mem::take(known);
    let (known_back, res) = tokio::task::spawn_blocking(move || {
        let res = sandwich_adopt_candidates(
            &mut known_owned,
            leader.pid,
            &anchors_owned,
            || list_live_pgid_members(leader.pgid, leader.start_time_ns),
            |anchor| verify_process_in_pgid(anchor, leader.pgid),
        );
        (known_owned, res)
    })
    .await
    .map_err(|err| RuntimeError::SupervisorUnavailable {
        reason: format!("pgid scan task failed: {err}"),
    })?;
    *known = known_back;
    res
}

/// Expands `known` with candidates returned by `scan` ONLY if at least one member in `anchors`
/// is still verified alive AND in the scanned PGID AFTER `scan` completes, guaranteeing the
/// PGID never emptied and could not have been recycled to an unrelated process.
fn sandwich_adopt_candidates<FScan, FVerifyInPgid>(
    known: &mut Vec<ProcessIdentity>,
    exclude_pid: u32,
    anchors: &[ProcessIdentity],
    scan: FScan,
    mut verify_in_pgid: FVerifyInPgid,
) -> Result<(), RuntimeError>
where
    FScan: FnOnce() -> Result<Vec<ProcessIdentity>, RuntimeError>,
    FVerifyInPgid: FnMut(ProcessIdentity) -> bool,
{
    if anchors.is_empty() {
        return Ok(());
    }
    let candidates = scan()?;
    if !anchors.iter().copied().any(&mut verify_in_pgid) {
        return Ok(());
    }
    for candidate in candidates {
        if candidate.pid != exclude_pid && !known.contains(&candidate) {
            known.push(candidate);
        }
    }
    Ok(())
}

async fn send_group_signal_or_allow_exited(
    identity: ProcessIdentity,
    signal: i32,
    authority: &SignalAuthority,
) -> Result<(), RuntimeError> {
    match signal_with_authority(identity, signal, authority).await {
        Ok(()) | Err(RuntimeError::ProcessNotFound { .. }) => Ok(()),
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::SudoSignalAuthority;
    use std::path::PathBuf;

    #[test]
    fn sandwich_adopt_table_covers_reused_pgid_escaped_anchor_and_live_descendant() {
        let id = |pid, pgid, start_time_ns| ProcessIdentity {
            pid,
            pgid,
            start_time_ns,
        };
        let leader5 = id(5000, 5000, 1_000);
        let surv5 = id(5001, 5000, 1_010);
        let desc5 = id(5002, 5000, 1_020);
        let reused5 = id(8888, 5000, 9_999);
        let leader6 = id(6000, 6000, 2_000);
        let escaped6 = id(6001, 6000, 2_010);
        let recycled6 = id(9999, 6000, 9_999);

        type SandwichCase = (
            &'static str,
            ProcessIdentity,
            Vec<ProcessIdentity>,
            Vec<ProcessIdentity>,
            Vec<ProcessIdentity>,
            bool,
            Vec<ProcessIdentity>,
        );
        let cases: Vec<SandwichCase> = vec![
            // All proven members exited -> reject unrelated reused PGID process
            (
                "all_exited_reused_pgid",
                leader5,
                vec![surv5],
                vec![leader5, surv5],
                vec![reused5],
                false,
                vec![surv5],
            ),
            // Anchor alive but left PGID via setsid() -> retain for individual cleanup, reject recycled PGID
            (
                "escaped_setsid_anchor",
                leader6,
                vec![escaped6],
                vec![escaped6],
                vec![recycled6],
                false,
                vec![escaped6],
            ),
            // Proven anchor still in PGID after scan -> adopt newly forked descendant
            (
                "live_anchor_adopts_descendant",
                leader5,
                vec![surv5],
                vec![surv5],
                vec![leader5, surv5, desc5],
                true,
                vec![surv5, desc5],
            ),
        ];

        for (name, leader, mut known, anchors, scanned, anchor_still_in_pgid, expected) in cases {
            sandwich_adopt_candidates(
                &mut known,
                leader.pid,
                &anchors,
                || Ok(scanned.clone()),
                |anchor| anchor_still_in_pgid && anchors.contains(&anchor),
            )
            .unwrap();
            assert_eq!(known, expected, "case {name}");
        }
    }

    #[test]
    fn sudo_signal_authority_is_recovered_from_retained_exited_record_and_preserved_on_peek() {
        let supervisor = ProcessSupervisor::new().unwrap();
        let leader = ProcessIdentity {
            pid: 7000,
            pgid: 7000,
            start_time_ns: 3_000,
        };
        let survivor = ProcessIdentity {
            pid: 7001,
            pgid: 7000,
            start_time_ns: 3_010,
        };
        let sudo_auth = SignalAuthority::Sudo {
            target_user: "foreman-lane".to_owned(),
            authority: SudoSignalAuthority::SignalHelper {
                helper_path: PathBuf::from("/usr/local/libexec/foreman-kill"),
            },
        };

        // Simulate leader exit having moved authority out of active `signal_authorities` into `exited_lanes`.
        supervisor
            .register_signal_authority(leader, sudo_auth.clone())
            .unwrap();
        let moved_auth = supervisor
            .signal_authorities
            .lock()
            .unwrap()
            .remove(&leader)
            .unwrap();
        record_exited_lane(
            &supervisor.exited_lanes,
            leader,
            ExitedLaneRecord {
                outcome: LaneExitOutcome::Exited { code: 0 },
                survivors: vec![survivor],
                authority: moved_auth,
            },
        );

        assert_eq!(supervisor.signal_authority_for(leader), sudo_auth);

        let mut known = Vec::new();
        let mut authority = SignalAuthority::Direct;
        supervisor.merge_pre_reap_survivors(leader, &mut known, &mut authority);
        assert_eq!(known, vec![survivor]);
        assert_eq!(authority, sudo_auth);
        assert!(supervisor.peek_exited_record(leader).is_some());

        supervisor.remove_exited_record(leader);
        assert!(supervisor.peek_exited_record(leader).is_none());
        assert_eq!(
            supervisor.signal_authority_for(leader),
            SignalAuthority::Direct
        );
    }
}
