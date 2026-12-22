use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use foreman_github::{
    AuthScope, Clock, GovernorConfig, Priority, RateLimitBucket, RateLimitGovernor, Sleeper,
};
use tokio::sync::{Barrier, oneshot};
use tokio::task::JoinSet;

use crate::common::quota_headers;

const LANES: usize = 30;
const SCOPES: usize = 8;
const SIMULATED_MUTATION_RTT: Duration = Duration::from_millis(50);
const SIMULATED_READ_RTT: Duration = Duration::from_millis(20);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rate_limit_governor_admits_30_lanes_across_8_scopes() {
    let origin_utc = DateTime::UNIX_EPOCH;
    let scheduler = Arc::new(DiscreteTimeScheduler::new(origin_utc, LANES));
    let gov_cfg = GovernorConfig::default();
    let mutation_spacing = gov_cfg.mutation_spacing;
    let governor = Arc::new(RateLimitGovernor::new(
        gov_cfg,
        scheduler.clone(),
        scheduler.clone(),
    ));

    let reset_ts = origin_utc.timestamp() + 3600;
    let scopes: Vec<AuthScope> = (0..SCOPES)
        .map(|r| AuthScope::from_installation_id((r + 1) as u64))
        .collect();

    let core_headers = quota_headers("core", 5000, 4500, reset_ts);
    let gql_headers = quota_headers("graphql", 5000, 4500, reset_ts);
    for scope in &scopes {
        governor.record_response_headers(scope, RateLimitBucket::Core, &core_headers);
        governor.record_response_headers(scope, RateLimitBucket::Graphql, &gql_headers);
    }

    let scope_in_flight: Arc<Vec<AtomicUsize>> =
        Arc::new((0..SCOPES).map(|_| AtomicUsize::new(0)).collect());
    let scope_peak_mutations: Arc<Vec<AtomicUsize>> =
        Arc::new((0..SCOPES).map(|_| AtomicUsize::new(0)).collect());
    let scope_mutation_times: Arc<Vec<Mutex<Vec<DateTime<Utc>>>>> =
        Arc::new((0..SCOPES).map(|_| Mutex::new(Vec::new())).collect());

    let barrier = Arc::new(Barrier::new(LANES));
    let admitted_total = Arc::new(AtomicU64::new(0));
    let mutations_total = Arc::new(AtomicU64::new(0));
    let breaches = Arc::new(AtomicU64::new(0));

    let mut set = JoinSet::new();
    for lane_idx in 0..LANES {
        let scope_idx = lane_idx % SCOPES;
        let scope = scopes[scope_idx].clone();
        let governor = Arc::clone(&governor);
        let scheduler = Arc::clone(&scheduler);
        let barrier = Arc::clone(&barrier);
        let admitted_total = Arc::clone(&admitted_total);
        let mutations_total = Arc::clone(&mutations_total);
        let breaches = Arc::clone(&breaches);
        let scope_in_flight = Arc::clone(&scope_in_flight);
        let scope_peak_mutations = Arc::clone(&scope_peak_mutations);
        let scope_mutation_times = Arc::clone(&scope_mutation_times);
        let core_h = core_headers.clone();
        let gql_h = gql_headers.clone();

        set.spawn(async move {
            barrier.wait().await;
            let workload = [
                (RateLimitBucket::Core, Priority::Normal, false, &core_h),
                (RateLimitBucket::Graphql, Priority::Normal, false, &gql_h),
                (RateLimitBucket::Core, Priority::Normal, true, &core_h),
                (RateLimitBucket::Graphql, Priority::Critical, true, &gql_h),
            ];
            for (bucket, priority, is_mutation, headers) in workload {
                match governor
                    .acquire(&scope, bucket, priority, is_mutation)
                    .await
                {
                    Ok(permit) => {
                        let admitted_at = governor.now();
                        admitted_total.fetch_add(1, Ordering::AcqRel);
                        if is_mutation {
                            let cur = scope_in_flight[scope_idx].fetch_add(1, Ordering::AcqRel) + 1;
                            scope_peak_mutations[scope_idx].fetch_max(cur, Ordering::AcqRel);
                            scope_mutation_times[scope_idx]
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .push(admitted_at);
                            mutations_total.fetch_add(1, Ordering::AcqRel);
                            scheduler.sleep(SIMULATED_MUTATION_RTT).await;
                            scope_in_flight[scope_idx].fetch_sub(1, Ordering::AcqRel);
                        } else {
                            scheduler.sleep(SIMULATED_READ_RTT).await;
                        }
                        permit.complete_with_headers(headers);
                    }
                    Err(_) => {
                        breaches.fetch_add(1, Ordering::AcqRel);
                    }
                }
            }
            scheduler.task_finished();
        });
    }

    while let Some(joined) = set.join_next().await {
        joined.expect("rate-limit lane completed");
    }

    let snap = governor.snapshot();
    let mut total_breaches = breaches.load(Ordering::Acquire);
    let mut leaked_permits = 0u64;
    for buckets in snap.scopes.values() {
        for bs in buckets.values() {
            total_breaches += bs.secondary_limits_hit;
            total_breaches += bs.requests_deferred;
            leaked_permits += u64::from(bs.in_flight);
        }
    }
    total_breaches += leaked_permits;

    let min_spacing = chrono::Duration::from_std(mutation_spacing)
        .unwrap_or_else(|_| chrono::Duration::seconds(1));
    for times_lock in scope_mutation_times.iter() {
        let mut times = times_lock.lock().unwrap_or_else(|e| e.into_inner()).clone();
        times.sort_unstable();
        for pair in times.windows(2) {
            if pair[1] - pair[0] < min_spacing {
                total_breaches += 1;
            }
        }
    }

    let max_concurrent_mutations_per_scope = scope_peak_mutations
        .iter()
        .map(|a| a.load(Ordering::Acquire))
        .max()
        .unwrap_or(0);

    let requests_admitted = admitted_total.load(Ordering::Acquire);
    let mutations_admitted = mutations_total.load(Ordering::Acquire);
    assert_eq!(total_breaches, 0);
    assert_eq!(requests_admitted, (LANES * 4) as u64);
    assert_eq!(mutations_admitted, (LANES * 2) as u64);
    assert_eq!(max_concurrent_mutations_per_scope, 1);
}

struct ScheduledWaiter {
    wake_at: DateTime<Utc>,
    seq: u64,
    tx: oneshot::Sender<()>,
}

impl PartialEq for ScheduledWaiter {
    fn eq(&self, other: &Self) -> bool {
        (self.wake_at, self.seq) == (other.wake_at, other.seq)
    }
}

impl Eq for ScheduledWaiter {}

impl PartialOrd for ScheduledWaiter {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ScheduledWaiter {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.wake_at, self.seq).cmp(&(other.wake_at, other.seq))
    }
}

struct SchedulerState {
    now: DateTime<Utc>,
    remaining_tasks: usize,
    next_seq: u64,
    waiters: BinaryHeap<Reverse<ScheduledWaiter>>,
}

impl SchedulerState {
    fn advance_if_quiescent(&mut self) {
        if self.remaining_tasks == 0 || self.waiters.len() < self.remaining_tasks {
            return;
        }
        let Some(Reverse(first)) = self.waiters.pop() else {
            return;
        };
        if first.wake_at > self.now {
            self.now = first.wake_at;
        }
        let _ = first.tx.send(());
        while let Some(Reverse(next)) = self.waiters.peek() {
            if next.wake_at <= self.now {
                if let Some(Reverse(w)) = self.waiters.pop() {
                    let _ = w.tx.send(());
                }
            } else {
                break;
            }
        }
    }
}

struct DiscreteTimeScheduler {
    state: Mutex<SchedulerState>,
}

impl DiscreteTimeScheduler {
    fn new(start: DateTime<Utc>, total_tasks: usize) -> Self {
        Self {
            state: Mutex::new(SchedulerState {
                now: start,
                remaining_tasks: total_tasks,
                next_seq: 0,
                waiters: BinaryHeap::new(),
            }),
        }
    }

    fn task_finished(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.remaining_tasks = st.remaining_tasks.saturating_sub(1);
        st.advance_if_quiescent();
    }
}

impl Clock for DiscreteTimeScheduler {
    fn now(&self) -> DateTime<Utc> {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).now
    }
}

impl Sleeper for DiscreteTimeScheduler {
    fn sleep(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        let rx = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let delta =
                chrono::Duration::from_std(duration).unwrap_or_else(|_| chrono::Duration::zero());
            let wake_at = st.now + delta;
            let seq = st.next_seq;
            st.next_seq += 1;
            let (tx, rx) = oneshot::channel();
            st.waiters
                .push(Reverse(ScheduledWaiter { wake_at, seq, tx }));
            st.advance_if_quiescent();
            rx
        };
        Box::pin(async move {
            let _ = rx.await;
        })
    }
}
