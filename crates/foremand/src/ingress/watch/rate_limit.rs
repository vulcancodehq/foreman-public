use std::collections::BTreeMap;

use foreman_github::{BucketSnapshot, RateLimitBucket, RateLimitGovernor};
use foreman_protocol::WatchEvent;
use foreman_store::events::GLOBAL_EVENT_REPO;

use crate::core::DaemonCore;
use crate::error::ForemandResult;

type AlertWindows = BTreeMap<RateLimitBucket, i64>;

pub(in crate::ingress) async fn reconcile_rate_limits(
    core: &DaemonCore,
    governor: &RateLimitGovernor,
) -> ForemandResult<()> {
    let lock = core.watch_reconcile_lock(GLOBAL_EVENT_REPO);
    let _guard = lock.lock().await;
    let snapshot = governor.snapshot();
    let now = snapshot.captured_at.timestamp();
    let alerts = snapshot
        .buckets
        .into_values()
        .filter_map(|bucket| {
            let reserve = governor.config().reserves_for(bucket.bucket).normal;
            quota_alert(bucket, now, reserve)
        })
        .collect::<Vec<_>>();
    core.commit_watch_state(
        GLOBAL_EVENT_REPO,
        now,
        move |previous: Option<AlertWindows>| {
            let previous = previous.unwrap_or_default();
            let mut active = AlertWindows::new();
            let mut events = Vec::new();
            for (bucket, limit) in alerts {
                let (remaining, reset_unix) = limit;
                active.insert(bucket, reset_unix);
                if previous.get(&bucket) != Some(&reset_unix) {
                    events.push(WatchEvent::RateLimitAlert {
                        resource: resource(bucket).to_owned(),
                        remaining: u64::from(remaining),
                        reset_unix,
                        ts_unix: now,
                    });
                }
            }
            (active, events)
        },
    )
    .await
}

fn quota_alert(
    bucket: BucketSnapshot,
    now: i64,
    reserve: u32,
) -> Option<(RateLimitBucket, (u32, i64))> {
    let remaining = bucket.remaining?;
    let reset = bucket.reset_at?.timestamp();
    let threshold = match bucket.limit {
        Some(limit) if reserve >= limit => (limit / 10).min(limit.saturating_sub(1)),
        _ => reserve,
    };
    (reset > now && (remaining == 0 || remaining < threshold))
        .then_some((bucket.bucket, (remaining, reset)))
}

const fn resource(bucket: RateLimitBucket) -> &'static str {
    match bucket {
        RateLimitBucket::Core => "core",
        RateLimitBucket::Graphql => "graphql",
        RateLimitBucket::Search => "search",
        RateLimitBucket::CodeSearch => "code_search",
        RateLimitBucket::AppTokens => "app_tokens",
    }
}
