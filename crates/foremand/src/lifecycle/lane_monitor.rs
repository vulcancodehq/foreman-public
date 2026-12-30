use std::collections::{BTreeMap, HashMap, HashSet};

use foreman_contract::config::{LanesConfig, parse_config};
use foreman_protocol::{LaneState, WatchEvent};
use foreman_runtime::{ProcessIdentity, list_live_pgid_members, verify_process_in_pgid};
use foreman_store::{LaneRecord, PullRecord};

use crate::config::LaneIdentityPolicy;
use crate::core::DaemonCore;
use crate::error::ForemandResult;

use super::{linked_pulls::linked_pull, persisted_identity};

const HISTORY_SECS: i64 = 30 * 86_400;
const HISTORY_ATTEMPTS: u32 = 20;

#[derive(Default)]
struct AttemptWatch {
    stalled: bool,
    overdue: bool,
    members: HashSet<ProcessIdentity>,
    members_changed_at: i64,
}

pub(crate) struct LaneMonitor {
    attempts: HashMap<String, AttemptWatch>,
    group_members: fn(ProcessIdentity) -> Option<Vec<ProcessIdentity>>,
}

impl Default for LaneMonitor {
    fn default() -> Self {
        Self {
            attempts: HashMap::new(),
            group_members: verified_group_members,
        }
    }
}

impl LaneMonitor {
    pub(crate) async fn check_once(&mut self, core: &DaemonCore) -> ForemandResult<()> {
        let now = core.clock.now_unix();
        let active = core.store.list_active_lanes(None).await?;
        let active_ids: HashSet<_> = active.iter().map(|lane| lane.attempt_id.as_str()).collect();
        self.attempts
            .retain(|attempt, _| active_ids.contains(attempt.as_str()));
        let mut running = BTreeMap::<_, Vec<_>>::new();
        for lane in active {
            if lane.state == LaneState::Running {
                running.entry(lane.repo.clone()).or_default().push(lane);
            } else if let Some(attempt) = self.attempts.get_mut(&lane.attempt_id) {
                attempt.members.clear();
            }
        }
        for (repo, lanes) in running {
            self.check_repo(core, &repo, lanes, now).await?;
        }
        Ok(())
    }

    async fn check_repo(
        &mut self,
        core: &DaemonCore,
        repo: &str,
        lanes: Vec<LaneRecord>,
        now: i64,
    ) -> ForemandResult<()> {
        let limits = core
            .store
            .get_repo(repo)
            .await?
            .and_then(|row| parse_config(row.config_yaml.as_deref()?).ok())
            .map_or_else(LanesConfig::default, |config| config.lanes);
        let durations = core
            .store
            .recent_lane_durations(
                repo,
                now.saturating_sub(HISTORY_SECS),
                now,
                HISTORY_ATTEMPTS,
            )
            .await?;
        let bound = OverdueBound::new(durations, limits.overdue_p90_multiple);
        let pulls = core.store.list_pulls(repo, Some("open")).await?;
        let idle_members = match core.config.lane_identity {
            LaneIdentityPolicy::RestrictedUsers { .. } => 2,
            LaneIdentityPolicy::DropUidGid { .. }
            | LaneIdentityPolicy::UnsafeCurrentUserForTests => 1,
        };
        for lane in lanes {
            let Some(candidate) = Candidate::observe(&lane, &pulls, &limits, bound, now) else {
                continue;
            };
            let attempt = self.attempts.entry(lane.attempt_id.clone()).or_default();
            if attempt.stalled && attempt.overdue {
                continue;
            }
            let activity = attempt
                .command_running(self.group_members, idle_members, &candidate)
                .await?;
            if candidate.stalled && !attempt.stalled && activity != Some(true) {
                core.emit_event(candidate.stalled_event()).await?;
                attempt.stalled = true;
            }
            if !attempt.overdue
                && let Some(bound) = candidate.overdue
            {
                core.emit_event(candidate.overdue_event(bound, activity))
                    .await?;
                attempt.overdue = true;
            }
        }
        Ok(())
    }
}

impl AttemptWatch {
    async fn command_running(
        &mut self,
        group_members: fn(ProcessIdentity) -> Option<Vec<ProcessIdentity>>,
        idle_members: usize,
        candidate: &Candidate<'_>,
    ) -> ForemandResult<Option<bool>> {
        let Some(identity) = persisted_identity(candidate.lane) else {
            return Ok(None);
        };
        let members = tokio::task::spawn_blocking(move || {
            group_members(identity).filter(|members| members.contains(&identity))
        })
        .await
        .map_err(|error| crate::error::ForemandError::TaskJoin(error.to_string()))?;
        let Some(members) = members else {
            return Ok(None);
        };
        let members = members.into_iter().collect();
        if self.members != members {
            self.members = members;
            self.members_changed_at = candidate.now;
        }
        let stable_secs = u64::try_from(candidate.now.saturating_sub(self.members_changed_at))
            .unwrap_or_default();
        Ok(Some(
            self.members.len() > idle_members
                && stable_secs < candidate.stall_limit.saturating_mul(60),
        ))
    }
}

#[derive(Clone, Copy)]
struct OverdueBound {
    p90_secs: f64,
    bound_secs: f64,
    samples: u64,
    multiple: f64,
}

impl OverdueBound {
    fn new(mut durations: Vec<i64>, multiple: u64) -> Option<Self> {
        let count = durations.len();
        if count < 4 || multiple == 0 {
            return None;
        }
        durations.sort_unstable();
        let p90_secs = durations[(9 * count).div_ceil(10) - 1] as f64;
        let multiple = multiple as f64;
        let bound_secs = p90_secs * multiple;
        if p90_secs <= 0.0 || !bound_secs.is_finite() {
            return None;
        }
        Some(Self {
            p90_secs,
            bound_secs,
            samples: count as u64,
            multiple,
        })
    }
}

struct Candidate<'a> {
    lane: &'a LaneRecord,
    pr: Option<u64>,
    now: i64,
    minutes: u64,
    stall_limit: u64,
    stalled: bool,
    overdue: Option<OverdueBound>,
}

impl<'a> Candidate<'a> {
    fn observe(
        lane: &'a LaneRecord,
        pulls: &[PullRecord],
        limits: &LanesConfig,
        bound: Option<OverdueBound>,
        now: i64,
    ) -> Option<Self> {
        let elapsed = u64::try_from(now.checked_sub(lane.started_at)?).ok()?;
        let minutes = elapsed / 60;
        let pr = pulls
            .iter()
            .rev()
            .find(|pr| linked_pull(pr, lane.issue, lane.pr_number))
            .map(|pr| pr.number);
        Some(Self {
            lane,
            pr,
            now,
            minutes,
            stall_limit: limits.stalled_alert_minutes,
            stalled: pr.is_none() && minutes >= limits.stalled_alert_minutes,
            overdue: bound.filter(|bound| elapsed as f64 >= bound.bound_secs),
        })
    }

    fn stalled_event(&self) -> WatchEvent {
        WatchEvent::LaneStalled {
            repo: self.lane.repo.clone(),
            issue: self.lane.issue,
            attempt: self.lane.attempt_num,
            minutes: self.minutes,
            limit: self.stall_limit,
            ts_unix: self.now,
        }
    }

    fn overdue_event(&self, bound: OverdueBound, command_running: Option<bool>) -> WatchEvent {
        WatchEvent::LaneOverdue {
            repo: self.lane.repo.clone(),
            issue: self.lane.issue,
            attempt: self.lane.attempt_num,
            minutes: self.minutes,
            bound_minutes: bound.bound_secs / 60.0,
            p90_minutes: bound.p90_secs / 60.0,
            samples: bound.samples,
            multiple: bound.multiple,
            pr: self.pr,
            command_running,
            ts_unix: self.now,
        }
    }
}

fn verified_group_members(identity: ProcessIdentity) -> Option<Vec<ProcessIdentity>> {
    if !verify_process_in_pgid(identity, identity.pgid) {
        return None;
    }
    list_live_pgid_members(identity.pgid, identity.start_time_ns).ok()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use foreman_store::test_support::{TempStore, make_repo, starting_lane};
    use std::sync::atomic::{AtomicU32, Ordering};

    use foreman_test_support::AtomicClock;

    use crate::{DaemonConfig, InMemoryBrokerClient, SidecarEndpoints};

    use super::*;

    const NOW: i64 = 1_700_000_000;
    const REPO: &str = "acme/app";

    async fn monitor_core() -> (TempStore, DaemonCore, Arc<AtomicClock>) {
        let store = TempStore::open().unwrap();
        let cfg = DaemonConfig::in_dir(store.path().parent().unwrap());
        let clock = AtomicClock::arc(NOW);
        let core = DaemonCore::new(
            cfg,
            store.store().clone(),
            Arc::new(InMemoryBrokerClient::new()),
            clock.clone(),
            SidecarEndpoints::in_dir(store.path().parent().unwrap()),
        )
        .unwrap();
        store.upsert_repo(foreman_store::RepoRecord {
            config_yaml: Some("contract: 2\nareas: [core]\nmerge:\n  required_checks: [CI]\nlanes:\n  stalled_alert_minutes: 1\n  overdue_p90_multiple: 1\n".to_owned()),
            ..make_repo(REPO)
        }).await.unwrap();
        (store, core, clock)
    }

    #[tokio::test]
    async fn restricted_lane_watch_counts_commands_beyond_the_resident_wrapper_and_harness() {
        let (_store, core, _) = monitor_core().await;
        let mut monitor = LaneMonitor {
            group_members: |leader| {
                let mut members = vec![
                    leader,
                    ProcessIdentity {
                        pid: leader.pid + 1,
                        ..leader
                    },
                ];
                if leader.pid == 200 {
                    members.push(ProcessIdentity {
                        pid: leader.pid + 2,
                        ..leader
                    });
                }
                Some(members)
            },
            ..LaneMonitor::default()
        };
        for (issue, pid) in [(1, 100), (2, 200)] {
            core.store
                .insert_lane(LaneRecord {
                    state: LaneState::Running,
                    started_at: NOW - 60,
                    pid: Some(pid),
                    start_time_ns: Some(1),
                    ..starting_lane(&issue.to_string(), REPO, issue, 1)
                })
                .await
                .unwrap();
        }
        for issue in 3..7 {
            core.store
                .insert_lane(LaneRecord {
                    state: LaneState::Exited,
                    started_at: NOW - 180,
                    ended_at: Some(NOW - 120),
                    ..starting_lane(&issue.to_string(), REPO, issue, 1)
                })
                .await
                .unwrap();
        }
        monitor.check_once(&core).await.unwrap();
        let events: Vec<WatchEvent> = core
            .store
            .query_events_since(Some(REPO), 0, 10)
            .await
            .unwrap()
            .into_iter()
            .map(|event| serde_json::from_str(&event.payload_json).unwrap())
            .collect();
        assert_eq!(events.len(), 3, "{events:?}");
        assert!(
            events
                .iter()
                .any(|event| matches!(event, WatchEvent::LaneStalled { issue: 1, .. }))
        );
        for (issue, active) in [(1, false), (2, true)] {
            assert!(
                events
                    .iter()
                    .any(|event| matches!(event, WatchEvent::LaneOverdue {
                issue: n, command_running: Some(running), ..
            } if *n == issue && *running == active))
            );
        }
        core.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn lane_stalls_with_a_resident_child_after_a_full_window_without_churn() {
        static CHILD_OFFSET: AtomicU32 = AtomicU32::new(2);
        let (_store, core, clock) = monitor_core().await;
        let mut monitor = LaneMonitor {
            group_members: |leader| {
                let offset = if leader.pid == 100 {
                    2
                } else {
                    CHILD_OFFSET.load(Ordering::Relaxed)
                };
                Some(vec![
                    leader,
                    ProcessIdentity {
                        pid: leader.pid + 1,
                        ..leader
                    },
                    ProcessIdentity {
                        pid: leader.pid + offset,
                        ..leader
                    },
                ])
            },
            ..LaneMonitor::default()
        };
        for (issue, pid) in [(1, 100), (2, 200)] {
            core.store
                .insert_lane(LaneRecord {
                    state: LaneState::Running,
                    started_at: NOW,
                    pid: Some(pid),
                    start_time_ns: Some(1),
                    ..starting_lane(&issue.to_string(), REPO, issue, 1)
                })
                .await
                .unwrap();
        }
        for (elapsed, child, expected) in
            [(0, 2, 0), (59, 2, 0), (60, 3, 1), (119, 3, 1), (120, 3, 2)]
        {
            CHILD_OFFSET.store(child, Ordering::Relaxed);
            clock.set(NOW + elapsed);
            monitor.check_once(&core).await.unwrap();
            let issues: Vec<_> = core
                .store
                .query_events_since(Some(REPO), 0, 10)
                .await
                .unwrap()
                .iter()
                .filter_map(|row| {
                    match serde_json::from_str::<WatchEvent>(&row.payload_json).unwrap() {
                        WatchEvent::LaneStalled { issue, .. } => Some(issue),
                        _ => None,
                    }
                })
                .collect();
            assert_eq!(
                issues,
                (1..=expected).collect::<Vec<_>>(),
                "elapsed {elapsed}"
            );
        }
        core.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn lane_watch_retains_alerts_for_active_attempts_only() {
        let (_store, core, _) = monitor_core().await;
        let mut monitor = LaneMonitor::default();
        for (issue, attempt, state) in [
            (1, "parked", LaneState::ParkedArmed),
            (2, "resuming", LaneState::Resuming),
            (3, "exited", LaneState::Exited),
            (4, "retired", LaneState::Retired),
        ] {
            let mut lane = starting_lane(attempt, REPO, issue, 1);
            lane.state = state;
            core.store.insert_lane(lane).await.unwrap();
            monitor.attempts.insert(
                attempt.to_owned(),
                AttemptWatch {
                    stalled: true,
                    overdue: true,
                    ..AttemptWatch::default()
                },
            );
        }
        monitor.check_once(&core).await.unwrap();
        assert_eq!(
            monitor
                .attempts
                .keys()
                .map(String::as_str)
                .collect::<HashSet<_>>(),
            HashSet::from(["parked", "resuming"])
        );
        core.shutdown().await.unwrap();
    }

    #[test]
    fn overdue_bound_requires_positive_history_and_multiplier() {
        assert!(OverdueBound::new(vec![0; 4], 3).is_none());
        assert!(OverdueBound::new(vec![60; 4], 0).is_none());
        assert!(OverdueBound::new(vec![60; 3], 3).is_none());
        assert!(matches!(
            OverdueBound::new(vec![60; 4], 3),
            Some(OverdueBound {
                bound_secs: 180.0,
                ..
            })
        ));
    }
}
