use crate::common;

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Waker};
use std::time::Duration;

use common::{ManualClock, RecordingSleeper, quota_headers};
use foreman_github::{
    AuthScope, BucketReserves, GitHubClient, GitHubError, GovernorConfig, Priority,
    RateLimitBucket, RateLimitGovernor, RateLimitReason, RequestOptions, SecretString, Sleeper,
};
use http::HeaderMap;
use serde_json::{Value, json};
use tokio::sync::{Notify, oneshot};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const NOW_TS: i64 = 1_800_000_000;

fn new_gov(
    cfg: GovernorConfig,
) -> (
    Arc<ManualClock>,
    Arc<RecordingSleeper>,
    Arc<RateLimitGovernor>,
) {
    let clock = ManualClock::at(NOW_TS);
    let sleeper = RecordingSleeper::advancing(Arc::clone(&clock));
    let gov = Arc::new(RateLimitGovernor::new(
        cfg,
        Arc::clone(&clock) as Arc<dyn foreman_github::Clock>,
        Arc::clone(&sleeper) as Arc<dyn foreman_github::Sleeper>,
    ));
    (clock, sleeper, gov)
}

fn new_client(
    uri: String,
    clock: &Arc<ManualClock>,
    sleeper: Arc<dyn Sleeper>,
) -> Arc<GitHubClient> {
    Arc::new(
        GitHubClient::builder()
            .api_base_url(uri)
            .clock(Arc::clone(clock) as Arc<dyn foreman_github::Clock>)
            .sleeper(sleeper)
            .build()
            .expect("build client"),
    )
}

#[tokio::test]
async fn priority_lanes_and_bucket_reserves_matrix_including_small_limit_clamping() {
    let reset_ts = NOW_TS + 1800;
    let (clock, sleeper, governor) = new_gov(GovernorConfig {
        core_reserves: BucketReserves {
            normal: 250,
            background: 750,
        },
        mutation_spacing: Duration::ZERO,
        default_secondary_backoff: Duration::from_secs(60),
        ..GovernorConfig::default()
    });
    let scope = AuthScope::named("matrix-caller");

    type ReserveCase = (
        &'static str,
        RateLimitBucket,
        u32,
        u32,
        Priority,
        Option<RateLimitReason>,
    );
    let cases: [ReserveCase; 14] = [
        (
            "core",
            RateLimitBucket::Core,
            5000,
            600,
            Priority::Background,
            Some(RateLimitReason::ReserveThreshold {
                remaining: 600,
                reserve: 750,
            }),
        ),
        (
            "core",
            RateLimitBucket::Core,
            5000,
            600,
            Priority::Normal,
            None,
        ),
        (
            "core",
            RateLimitBucket::Core,
            5000,
            600,
            Priority::Critical,
            None,
        ),
        (
            "core",
            RateLimitBucket::Core,
            5000,
            100,
            Priority::Background,
            Some(RateLimitReason::ReserveThreshold {
                remaining: 100,
                reserve: 750,
            }),
        ),
        (
            "core",
            RateLimitBucket::Core,
            5000,
            100,
            Priority::Normal,
            Some(RateLimitReason::ReserveThreshold {
                remaining: 100,
                reserve: 250,
            }),
        ),
        (
            "core",
            RateLimitBucket::Core,
            5000,
            100,
            Priority::Critical,
            None,
        ),
        (
            "core",
            RateLimitBucket::Core,
            5000,
            0,
            Priority::Critical,
            Some(RateLimitReason::PrimaryExhausted),
        ),
        (
            "search",
            RateLimitBucket::Search,
            30,
            29,
            Priority::Normal,
            None,
        ),
        (
            "search",
            RateLimitBucket::Search,
            30,
            29,
            Priority::Background,
            None,
        ),
        (
            "search",
            RateLimitBucket::Search,
            30,
            7,
            Priority::Background,
            Some(RateLimitReason::ReserveThreshold {
                remaining: 7,
                reserve: 8,
            }),
        ),
        (
            "search",
            RateLimitBucket::Search,
            30,
            7,
            Priority::Normal,
            None,
        ),
        (
            "core",
            RateLimitBucket::Core,
            60,
            59,
            Priority::Normal,
            None,
        ),
        (
            "core",
            RateLimitBucket::Core,
            60,
            59,
            Priority::Background,
            None,
        ),
        (
            "core",
            RateLimitBucket::Core,
            5000,
            0,
            Priority::Critical,
            Some(RateLimitReason::PrimaryExhausted),
        ),
    ];

    for (idx, (res, bucket, limit, rem, prio, expected_reason)) in cases.into_iter().enumerate() {
        let win_reset = reset_ts + (idx as i64) * 10;
        governor.record_response_headers(
            &scope,
            bucket,
            &quota_headers(res, limit, rem, win_reset),
        );
        let res = governor.acquire(&scope, bucket, prio, false).await;
        match expected_reason {
            None => drop(res.unwrap_or_else(|e| panic!("row {idx} expected Ok, got {e:?}"))),
            Some(want) => {
                let err = res.expect_err(&format!("row {idx} expected RateLimited"));
                assert!(
                    matches!(err, GitHubError::RateLimited { bucket: b, priority: p, ref reason, .. }
                        if b == bucket && p == prio && *reason == want),
                    "row {idx}: got {err:?}, want {want:?}"
                );
            }
        }
    }

    clock.advance(Duration::from_secs(2000));
    drop(
        governor
            .acquire(&scope, RateLimitBucket::Core, Priority::Background, false)
            .await
            .expect("Background allowed after reset"),
    );
    assert!(sleeper.recorded().is_empty());
}

#[tokio::test]
async fn primary_quota_is_isolated_per_auth_identity_so_exhausted_lane_never_blocks_reviewer() {
    let now_ts = 1_800_000_000_i64;
    let reset_ts = now_ts + 3600;
    let clock = ManualClock::at(now_ts);
    let sleeper = RecordingSleeper::advancing(Arc::clone(&clock));

    let lane_scope = AuthScope::from_token(&SecretString::from("ghs_lane_installation_token"));
    let reviewer_scope =
        AuthScope::from_token(&SecretString::from("ghs_reviewer_installation_token"));

    let governor = RateLimitGovernor::new(
        GovernorConfig::default(),
        Arc::clone(&clock) as Arc<dyn foreman_github::Clock>,
        Arc::clone(&sleeper) as Arc<dyn foreman_github::Sleeper>,
    );

    governor.record_response_headers(
        &lane_scope,
        RateLimitBucket::Core,
        &quota_headers("core", 5000, 0, reset_ts),
    );

    let rev_crit = governor
        .acquire(
            &reviewer_scope,
            RateLimitBucket::Core,
            Priority::Critical,
            false,
        )
        .await
        .expect("Reviewer Critical must not be blocked by Lane exhaustion");
    rev_crit.complete_with_headers(&quota_headers("core", 5000, 4999, reset_ts));

    let rev_norm = governor
        .acquire(
            &reviewer_scope,
            RateLimitBucket::Core,
            Priority::Normal,
            false,
        )
        .await
        .expect("Reviewer Normal must not be blocked by Lane exhaustion");
    rev_norm.complete_with_headers(&quota_headers("core", 5000, 4998, reset_ts));

    let lane_err = governor
        .acquire(
            &lane_scope,
            RateLimitBucket::Core,
            Priority::Critical,
            false,
        )
        .await
        .expect_err("Lane must remain exhausted after Reviewer updates");
    assert!(matches!(
        lane_err,
        GitHubError::RateLimited {
            reason: RateLimitReason::PrimaryExhausted,
            ..
        }
    ));

    let lane_snap = governor.snapshot_for(&lane_scope);
    let rev_snap = governor.snapshot_for(&reviewer_scope);
    assert_eq!(lane_snap.buckets[&RateLimitBucket::Core].remaining, Some(0));
    assert_eq!(
        rev_snap.buckets[&RateLimitBucket::Core].remaining,
        Some(4998)
    );
}

#[tokio::test]
async fn secondary_backoff_spans_all_buckets_for_same_token_but_isolates_distinct_tokens() {
    let now_ts = 1_800_000_000_i64;
    let clock = ManualClock::at(now_ts);
    let sleeper = RecordingSleeper::advancing(Arc::clone(&clock));

    let token_a = AuthScope::from_token(&SecretString::from("ghs_token_a"));
    let token_b = AuthScope::from_token(&SecretString::from("ghs_token_b"));

    let governor = RateLimitGovernor::new(
        GovernorConfig {
            mutation_spacing: Duration::ZERO,
            ..GovernorConfig::default()
        },
        Arc::clone(&clock) as Arc<dyn foreman_github::Clock>,
        Arc::clone(&sleeper) as Arc<dyn foreman_github::Sleeper>,
    );

    governor.record_secondary_limit(
        &token_a,
        RateLimitBucket::Core,
        Some(Duration::from_secs(45)),
    );

    for bucket in [
        RateLimitBucket::Core,
        RateLimitBucket::Graphql,
        RateLimitBucket::Search,
    ] {
        let p = governor
            .acquire(&token_b, bucket, Priority::Normal, false)
            .await
            .expect("distinct token must be unaffected");
        drop(p);
    }
    assert!(sleeper.recorded().is_empty());

    let p_gql = governor
        .acquire(&token_a, RateLimitBucket::Graphql, Priority::Normal, false)
        .await
        .expect("token_a Graphql sleeps then proceeds");
    drop(p_gql);
    governor.record_secondary_limit(
        &token_a,
        RateLimitBucket::Core,
        Some(Duration::from_secs(45)),
    );
    let p_search = governor
        .acquire(&token_a, RateLimitBucket::Search, Priority::Normal, false)
        .await
        .expect("token_a Search sleeps then proceeds");
    drop(p_search);

    assert_eq!(
        sleeper.recorded(),
        vec![Duration::from_secs(45), Duration::from_secs(45)]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn in_flight_permits_prevent_30_concurrent_critical_callers_oversubscribing_remaining_1() {
    let now_ts = 1_800_000_000_i64;
    let reset_ts = now_ts + 3600;
    let clock = ManualClock::at(now_ts);
    let sleeper = RecordingSleeper::advancing(Arc::clone(&clock));
    let scope = AuthScope::named("burst-scope");

    let governor = Arc::new(RateLimitGovernor::new(
        GovernorConfig {
            mutation_spacing: Duration::ZERO,
            ..GovernorConfig::default()
        },
        Arc::clone(&clock) as Arc<dyn foreman_github::Clock>,
        Arc::clone(&sleeper) as Arc<dyn foreman_github::Sleeper>,
    ));

    governor.record_response_headers(
        &scope,
        RateLimitBucket::Core,
        &quota_headers("core", 5000, 1, reset_ts),
    );

    let barrier = Arc::new(tokio::sync::Barrier::new(30));
    let mut handles = Vec::with_capacity(30);

    for _ in 0..30 {
        let gov = Arc::clone(&governor);
        let scope = scope.clone();
        let barrier = Arc::clone(&barrier);
        handles.push(tokio::spawn(async move {
            barrier.wait().await;
            gov.acquire(&scope, RateLimitBucket::Core, Priority::Critical, false)
                .await
        }));
    }

    let mut held_permits = Vec::new();
    let mut deferred = 0usize;
    for h in handles {
        match h.await.expect("join") {
            Ok(permit) => held_permits.push(permit),
            Err(GitHubError::RateLimited {
                reason: RateLimitReason::PrimaryExhausted,
                ..
            }) => deferred += 1,
            Err(other) => panic!("unexpected error: {other:?}"),
        }
    }

    assert_eq!(held_permits.len(), 1);
    assert_eq!(deferred, 29);
    assert_eq!(
        governor.snapshot_for(&scope).buckets[&RateLimitBucket::Core].in_flight,
        1
    );

    drop(held_permits);
    assert_eq!(
        governor.snapshot_for(&scope).buckets[&RateLimitBucket::Core].in_flight,
        0
    );

    let next_reset_ts = reset_ts + 3600;
    governor.record_response_headers(
        &scope,
        RateLimitBucket::Core,
        &quota_headers("core", 5000, 251, next_reset_ts),
    );
    let n1 = governor
        .acquire(&scope, RateLimitBucket::Core, Priority::Normal, false)
        .await
        .expect("1st Normal (effective 251)");
    let n2 = governor
        .acquire(&scope, RateLimitBucket::Core, Priority::Normal, false)
        .await
        .expect("2nd Normal (effective 250)");
    let n3 = governor
        .acquire(&scope, RateLimitBucket::Core, Priority::Normal, false)
        .await
        .expect_err("3rd Normal (effective 249 < 250) must defer");
    assert!(matches!(
        n3,
        GitHubError::RateLimited {
            reason: RateLimitReason::ReserveThreshold {
                remaining: 249,
                reserve: 250
            },
            ..
        }
    ));
    drop((n1, n2));
}

/// Deterministic gated sleeper for testing concurrent backoff wakeups without real sleeps.
struct GatedSleeper {
    pending: Mutex<Vec<(Duration, oneshot::Sender<()>)>>,
    arrived: Notify,
}

impl GatedSleeper {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            pending: Mutex::new(Vec::new()),
            arrived: Notify::new(),
        })
    }

    async fn wait_for_pending(&self, count: usize) {
        loop {
            let notified = self.arrived.notified();
            if self.pending.lock().unwrap().len() >= count {
                return;
            }
            notified.await;
        }
    }

    fn take_all(&self) -> Vec<(Duration, oneshot::Sender<()>)> {
        let mut guard = self.pending.lock().unwrap();
        std::mem::take(&mut *guard)
    }
}

impl Sleeper for GatedSleeper {
    fn sleep(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().push((duration, tx));
        self.arrived.notify_waiters();
        Box::pin(async move {
            let _ = rx.await;
        })
    }
}

async fn spawn_two_queued_mutations(
    governor: &Arc<RateLimitGovernor>,
    scope: &AuthScope,
    clock: &Arc<ManualClock>,
    sleeper: &Arc<GatedSleeper>,
) -> (
    tokio::task::JoinHandle<chrono::DateTime<chrono::Utc>>,
    tokio::task::JoinHandle<chrono::DateTime<chrono::Utc>>,
    Vec<(Duration, oneshot::Sender<()>)>,
) {
    drop(
        governor
            .acquire(scope, RateLimitBucket::Core, Priority::Normal, true)
            .await
            .expect("m0 immediate"),
    );
    let mut tasks = Vec::new();
    for expected in [1, 2] {
        let (g, s, c) = (Arc::clone(governor), scope.clone(), Arc::clone(clock));
        tasks.push(tokio::spawn(async move {
            let _p = g
                .acquire(&s, RateLimitBucket::Core, Priority::Normal, true)
                .await
                .expect("queued mutation");
            c.current()
        }));
        sleeper.wait_for_pending(expected).await;
    }
    let initial = sleeper.take_all();
    let mut it = tasks.into_iter();
    (it.next().unwrap(), it.next().unwrap(), initial)
}

#[tokio::test]
async fn queued_mutations_re_enforce_spacing_after_secondary_backoff_and_runtime_stalls() {
    {
        let clock = ManualClock::at(NOW_TS);
        let sleeper = GatedSleeper::new();
        let scope = AuthScope::named("mutation-reschedule");
        let governor = Arc::new(RateLimitGovernor::new(
            GovernorConfig {
                mutation_spacing: Duration::from_secs(1),
                ..GovernorConfig::default()
            },
            Arc::clone(&clock) as Arc<dyn foreman_github::Clock>,
            Arc::clone(&sleeper) as Arc<dyn foreman_github::Sleeper>,
        ));

        let (mut m2, mut m3, initial_sleeps) =
            spawn_two_queued_mutations(&governor, &scope, &clock, &sleeper).await;
        let mut initial_durs: Vec<Duration> = initial_sleeps.iter().map(|(d, _)| *d).collect();
        initial_durs.sort();
        assert_eq!(
            initial_durs,
            vec![Duration::from_secs(1), Duration::from_secs(2)]
        );

        governor.record_secondary_limit(
            &scope,
            RateLimitBucket::Core,
            Some(Duration::from_secs(30)),
        );
        clock.advance(Duration::from_secs(2));
        for (_, tx) in initial_sleeps {
            let _ = tx.send(());
        }

        sleeper.wait_for_pending(2).await;
        let backoff_sleeps = sleeper.take_all();
        assert_eq!(backoff_sleeps.len(), 2);
        assert!(
            backoff_sleeps
                .iter()
                .all(|(d, _)| *d == Duration::from_secs(28))
        );

        clock.advance(Duration::from_secs(28));
        for (_, tx) in backoff_sleeps {
            let _ = tx.send(());
        }

        sleeper.wait_for_pending(1).await;
        let rescheduled = sleeper.take_all();
        assert_eq!(rescheduled.len(), 1);
        assert_eq!(rescheduled[0].0, Duration::from_secs(1));

        clock.advance(Duration::from_secs(1));
        let _ = rescheduled.into_iter().next().unwrap().1.send(());
        let _ = (&mut m2).await.expect("m2 joined");
        let _ = (&mut m3).await.expect("m3 joined");
    }

    {
        let clock = ManualClock::at(NOW_TS);
        let sleeper = GatedSleeper::new();
        let scope = AuthScope::named("stalled-writers");
        let governor = Arc::new(RateLimitGovernor::new(
            GovernorConfig {
                mutation_spacing: Duration::from_secs(1),
                ..GovernorConfig::default()
            },
            Arc::clone(&clock) as Arc<dyn foreman_github::Clock>,
            Arc::clone(&sleeper) as Arc<dyn foreman_github::Sleeper>,
        ));

        let (mut w1, mut w2, initial_sleeps) =
            spawn_two_queued_mutations(&governor, &scope, &clock, &sleeper).await;
        clock.advance(Duration::from_secs(3));
        for (_, tx) in initial_sleeps {
            let _ = tx.send(());
        }

        sleeper.wait_for_pending(1).await;
        let re_spaced = sleeper.take_all();
        assert_eq!(re_spaced.len(), 1);
        assert_eq!(re_spaced[0].0, Duration::from_secs(1));

        clock.advance(Duration::from_secs(1));
        let _ = re_spaced.into_iter().next().unwrap().1.send(());
        let mut admitted = [(&mut w1).await.expect("w1"), (&mut w2).await.expect("w2")];
        admitted.sort();
        assert_eq!(
            (admitted[1] - admitted[0]).to_std().unwrap(),
            Duration::from_secs(1),
            "actual admission timestamps must remain spaced by mutation_spacing after a stall"
        );
    }
}

#[tokio::test]
async fn secondary_rate_limit_429_and_403_retry_after_gate_concurrent_callers() {
    let cases = [
        (
            429u16,
            "/repos/vulcancodehq/foreman/issues",
            45u64,
            "You have exceeded a secondary rate limit.",
            vec![Priority::Critical],
        ),
        (
            403u16,
            "/repos/vulcancodehq/foreman/pulls",
            30u64,
            "Triggered abuse detection mechanism.",
            vec![
                Priority::Critical,
                Priority::Normal,
                Priority::Background,
                Priority::Normal,
                Priority::Critical,
            ],
        ),
    ];

    for (status, uri, retry_secs, msg, followup_prios) in cases {
        let server = MockServer::start().await;
        let clock = ManualClock::at(NOW_TS);
        let sleeper = GatedSleeper::new();

        let mut first = ResponseTemplate::new(status)
            .insert_header("retry-after", retry_secs.to_string())
            .set_body_json(json!({ "message": msg }));
        let mut second = ResponseTemplate::new(200).set_body_json(json!([]));
        if status == 429 {
            first = first
                .insert_header("x-ratelimit-resource", "core")
                .insert_header("x-ratelimit-limit", "5000")
                .insert_header("x-ratelimit-remaining", "4800")
                .insert_header("x-ratelimit-reset", format!("{}", NOW_TS + 3600));
            second = second
                .insert_header("x-ratelimit-resource", "core")
                .insert_header("x-ratelimit-limit", "5000")
                .insert_header("x-ratelimit-remaining", "4799")
                .insert_header("x-ratelimit-reset", format!("{}", NOW_TS + 3600));
        }

        Mock::given(method("GET"))
            .and(path(uri))
            .respond_with(first)
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(uri))
            .respond_with(second)
            .mount(&server)
            .await;

        let client = new_client(server.uri(), &clock, sleeper.clone());
        let token = SecretString::from(format!("ghs_sec_{status}"));
        let err = client
            .get::<Value>(&token, uri, RequestOptions::with_priority(Priority::Normal))
            .await
            .expect_err("must map to SecondaryRateLimited");
        assert!(matches!(
            err,
            GitHubError::SecondaryRateLimited {
                bucket: RateLimitBucket::Core,
                retry_after,
                ..
            } if retry_after == Duration::from_secs(retry_secs)
        ));

        if status == 429 {
            let core_snap = &client.rate_limit_snapshot().buckets[&RateLimitBucket::Core];
            assert_eq!(core_snap.secondary_limits_hit, 1);
            assert_eq!(core_snap.limit, Some(5000));
            assert_eq!(core_snap.remaining, Some(4800));
            assert!(core_snap.secondary_retry_until.is_some());
        }

        let mut handles = Vec::new();
        for prio in followup_prios {
            let (c, t) = (Arc::clone(&client), token.clone());
            handles.push(tokio::spawn(async move {
                c.get::<Value>(&t, uri, RequestOptions::with_priority(prio))
                    .await
                    .expect("succeeds after Retry-After wait")
            }));
        }
        sleeper.wait_for_pending(handles.len()).await;
        let retry_after = Duration::from_secs(retry_secs);
        clock.advance(retry_after);
        for (wait, wake) in sleeper.take_all() {
            assert_eq!(wait, retry_after);
            wake.send(()).unwrap();
        }
        for h in handles {
            assert_eq!(h.await.expect("join"), json!([]));
        }

        if status == 429 {
            assert_eq!(
                client.rate_limit_snapshot().buckets[&RateLimitBucket::Core].remaining,
                Some(4799)
            );
        }
    }
}

#[tokio::test]
async fn cancelled_mutation_waiter_frees_its_slot_between_queued_writes() {
    let clock = ManualClock::at(NOW_TS);
    let sleeper = GatedSleeper::new();
    let scope = AuthScope::named("writes");
    let governor = RateLimitGovernor::new(
        GovernorConfig::default(),
        Arc::clone(&clock) as Arc<dyn foreman_github::Clock>,
        Arc::clone(&sleeper) as Arc<dyn Sleeper>,
    );
    let acquire = || governor.acquire(&scope, RateLimitBucket::Core, Priority::Critical, true);
    drop(acquire().await.unwrap());

    let mut cx = Context::from_waker(Waker::noop());
    let mut cancelled = Box::pin(acquire());
    let mut queued = Box::pin(acquire());
    assert!(cancelled.as_mut().poll(&mut cx).is_pending());
    assert!(queued.as_mut().poll(&mut cx).is_pending());
    let [(_, cancelled_wake), (queued_wait, queued_wake)] = sleeper.take_all().try_into().unwrap();
    assert_eq!(queued_wait, Duration::from_secs(2));
    drop(cancelled);
    assert!(cancelled_wake.is_closed());
    assert_eq!(
        governor.snapshot_for(&scope).buckets[&RateLimitBucket::Core].in_flight,
        0
    );

    let mut replacement = Box::pin(acquire());
    assert!(replacement.as_mut().poll(&mut cx).is_pending());
    let [(wait, wake)] = sleeper.take_all().try_into().unwrap();
    assert_eq!(wait, Duration::from_secs(1));
    clock.advance(wait);
    wake.send(()).unwrap();
    assert!(matches!(
        replacement.as_mut().poll(&mut cx),
        std::task::Poll::Ready(Ok(_))
    ));

    clock.advance(queued_wait - wait);
    queued_wake.send(()).unwrap();
    assert!(matches!(
        queued.as_mut().poll(&mut cx),
        std::task::Poll::Ready(Ok(_))
    ));
}

#[tokio::test]
async fn rate_limit_snapshot_tracks_multiple_buckets_from_response_headers() {
    let server = MockServer::start().await;
    let now_ts = 1_800_000_000_i64;
    let clock = ManualClock::at(now_ts);

    Mock::given(method("GET"))
        .and(path("/search/issues"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-ratelimit-resource", "search")
                .insert_header("x-ratelimit-limit", "30")
                .insert_header("x-ratelimit-remaining", "28")
                .insert_header("x-ratelimit-reset", format!("{}", now_ts + 60))
                .set_body_json(json!({ "total_count": 0 })),
        )
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-ratelimit-resource", "graphql")
                .insert_header("x-ratelimit-limit", "5000")
                .insert_header("x-ratelimit-remaining", "4995")
                .insert_header("x-ratelimit-reset", format!("{}", now_ts + 3600))
                .set_body_json(json!({ "data": { "viewer": { "login": "foreman-bot" } } })),
        )
        .mount(&server)
        .await;

    let client = GitHubClient::builder()
        .api_base_url(server.uri())
        .clock(clock)
        .build()
        .expect("build client");
    let token = SecretString::from("ghs_telemetry");

    let _: Value = client
        .get(
            &token,
            "/search/issues?q=is:open",
            RequestOptions::default(),
        )
        .await
        .expect("search");
    let _: Value = client
        .graphql(
            &token,
            "query { viewer { login } }",
            &json!({}),
            RequestOptions::default(),
        )
        .await
        .expect("graphql");

    let snap = client.rate_limit_snapshot();
    assert_eq!(snap.buckets[&RateLimitBucket::Search].limit, Some(30));
    assert_eq!(snap.buckets[&RateLimitBucket::Search].remaining, Some(28));
    assert_eq!(snap.buckets[&RateLimitBucket::Graphql].limit, Some(5000));
    assert_eq!(
        snap.buckets[&RateLimitBucket::Graphql].remaining,
        Some(4995)
    );

    let serialized = serde_json::to_string(&snap).expect("serialize snapshot");
    assert!(serialized.contains("\"graphql\""));
    assert!(serialized.contains("\"search\""));
    assert!(!serialized.contains("ghs_telemetry"));
}

#[tokio::test]
async fn conservative_reset_window_reconciliation_prevents_delayed_responses_restoring_exhausted_quota()
 {
    let now_ts = 1_800_000_000_i64;
    let reset_ts = now_ts + 3600;
    let clock = ManualClock::at(now_ts);
    let sleeper = RecordingSleeper::advancing(Arc::clone(&clock));
    let scope = AuthScope::named("reconcile-scope");

    let governor = RateLimitGovernor::new(
        GovernorConfig {
            mutation_spacing: Duration::ZERO,
            ..GovernorConfig::default()
        },
        Arc::clone(&clock) as Arc<dyn foreman_github::Clock>,
        Arc::clone(&sleeper) as Arc<dyn foreman_github::Sleeper>,
    );

    governor.record_response_headers(
        &scope,
        RateLimitBucket::Core,
        &quota_headers("core", 5000, 2, reset_ts),
    );

    let permit_a = governor
        .acquire(&scope, RateLimitBucket::Core, Priority::Critical, false)
        .await
        .expect("permit A");
    let permit_b = governor
        .acquire(&scope, RateLimitBucket::Core, Priority::Critical, false)
        .await
        .expect("permit B");

    permit_b.complete_with_headers(&quota_headers("core", 5000, 0, reset_ts));

    permit_a.complete_with_headers(&quota_headers("core", 5000, 1, reset_ts));

    assert_eq!(
        governor.snapshot_for(&scope).buckets[&RateLimitBucket::Core].remaining,
        Some(0)
    );

    governor.record_response_headers(
        &scope,
        RateLimitBucket::Core,
        &quota_headers("core", 5000, 4999, reset_ts - 3600),
    );
    assert_eq!(
        governor.snapshot_for(&scope).buckets[&RateLimitBucket::Core].remaining,
        Some(0)
    );

    let err = governor
        .acquire(&scope, RateLimitBucket::Core, Priority::Critical, false)
        .await
        .expect_err("exhausted quota must not be restored by delayed response");
    assert!(matches!(
        err,
        GitHubError::RateLimited {
            reason: RateLimitReason::PrimaryExhausted,
            ..
        }
    ));

    governor.record_response_headers(
        &scope,
        RateLimitBucket::Core,
        &quota_headers("core", 5000, 4999, reset_ts + 3600),
    );
    let next_window = governor
        .acquire(&scope, RateLimitBucket::Core, Priority::Critical, false)
        .await
        .expect("newer reset window advances quota");
    drop(next_window);
}

#[tokio::test]
async fn graphql_http_200_rate_limited_distinguishes_secondary_backoff_from_primary_exhaustion() {
    let reset_ts = NOW_TS + 3600;
    for is_secondary in [true, false] {
        let server = MockServer::start().await;
        let clock = ManualClock::at(NOW_TS);
        let sleeper = RecordingSleeper::advancing(Arc::clone(&clock));

        let gql_resp = if is_secondary {
            ResponseTemplate::new(200)
                .insert_header("retry-after", "30")
                .set_body_json(json!({
                    "data": null,
                    "errors": [{ "type": "RATE_LIMITED", "message": "You have exceeded a secondary rate limit" }]
                }))
        } else {
            ResponseTemplate::new(200)
                .insert_header("x-ratelimit-resource", "graphql")
                .insert_header("x-ratelimit-limit", "5000")
                .insert_header("x-ratelimit-remaining", "0")
                .insert_header("x-ratelimit-reset", format!("{reset_ts}"))
                .set_body_json(json!({
                    "data": null,
                    "errors": [{ "type": "RATE_LIMITED", "message": "API rate limit exceeded for user ID 12345." }]
                }))
        };
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .respond_with(gql_resp)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/repos/vulcancodehq/foreman"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "ok": true })))
            .expect(1)
            .mount(&server)
            .await;

        let client = new_client(server.uri(), &clock, sleeper.clone());
        let token = SecretString::from(if is_secondary {
            "ghs_gql_200_sec"
        } else {
            "ghs_gql_200_pri"
        });
        let err = client
            .graphql::<_, Value>(
                &token,
                "query { viewer { login } }",
                &json!({}),
                RequestOptions::default(),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, GitHubError::GraphQl { .. }));

        let rest: Value = client
            .get(
                &token,
                "/repos/vulcancodehq/foreman",
                RequestOptions::with_priority(Priority::Critical),
            )
            .await
            .unwrap();
        assert_eq!(rest["ok"], true);
        if is_secondary {
            assert_eq!(sleeper.recorded(), vec![Duration::from_secs(30)]);
        } else {
            assert!(sleeper.recorded().is_empty());
            let next_gql = client
                .graphql::<_, Value>(
                    &token,
                    "query { viewer { login } }",
                    &json!({}),
                    RequestOptions::with_priority(Priority::Critical),
                )
                .await
                .unwrap_err();
            assert!(matches!(
                next_gql,
                GitHubError::RateLimited {
                    bucket: RateLimitBucket::Graphql,
                    reason: RateLimitReason::PrimaryExhausted,
                    ..
                }
            ));
        }
    }
}

#[tokio::test]
async fn code_search_bucket_is_separate_from_search_bucket_with_10_per_min_reserves() {
    let server = MockServer::start().await;
    let now_ts = 1_800_000_000_i64;
    let reset_ts = now_ts + 60;
    let clock = ManualClock::at(now_ts);

    Mock::given(method("GET"))
        .and(path("/search/code"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-ratelimit-resource", "code_search")
                .insert_header("x-ratelimit-limit", "10")
                .insert_header("x-ratelimit-remaining", "2")
                .insert_header("x-ratelimit-reset", format!("{reset_ts}"))
                .set_body_json(json!({ "total_count": 1 })),
        )
        .expect(2)
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/search/issues"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-ratelimit-resource", "search")
                .insert_header("x-ratelimit-limit", "30")
                .insert_header("x-ratelimit-remaining", "29")
                .insert_header("x-ratelimit-reset", format!("{reset_ts}"))
                .set_body_json(json!({ "total_count": 5 })),
        )
        .expect(1)
        .mount(&server)
        .await;

    let client = GitHubClient::builder()
        .api_base_url(server.uri())
        .clock(clock)
        .build()
        .expect("build client");

    let token = SecretString::from("ghs_code_search_tok");
    let scope = AuthScope::from_token(&token);

    let _: Value = client
        .get(&token, "/search/code?q=foreman", RequestOptions::default())
        .await
        .expect("initial code search");

    let snap = client.rate_limit_snapshot_for(&scope);
    assert_eq!(snap.buckets[&RateLimitBucket::CodeSearch].limit, Some(10));
    assert_eq!(
        snap.buckets[&RateLimitBucket::CodeSearch].remaining,
        Some(2)
    );
    assert_eq!(snap.buckets[&RateLimitBucket::Search].remaining, None);

    let issues: Value = client
        .get(
            &token,
            "/search/issues?q=is:open",
            RequestOptions::with_priority(Priority::Normal),
        )
        .await
        .expect("Normal /search/issues must not be blocked by CodeSearch remaining=2");
    assert_eq!(issues["total_count"], 5);

    let bg_err = client
        .get::<Value>(
            &token,
            "/search/code?q=foreman",
            RequestOptions::with_priority(Priority::Background),
        )
        .await
        .expect_err("Background code search must yield below reserve=3");
    assert!(matches!(
        bg_err,
        GitHubError::RateLimited {
            bucket: RateLimitBucket::CodeSearch,
            priority: Priority::Background,
            reason: RateLimitReason::ReserveThreshold {
                remaining: 2,
                reserve: 3
            },
            ..
        }
    ));

    let norm_ok: Value = client
        .get(
            &token,
            "/search/code?q=foreman",
            RequestOptions::with_priority(Priority::Normal),
        )
        .await
        .expect("Normal code search proceeds at remaining=2 (>= reserve 1)");
    assert_eq!(norm_ok["total_count"], 1);
}

#[tokio::test]
async fn token_hash_scopes_are_evicted_by_ttl_and_capacity_while_installation_scopes_persist() {
    let now_ts = 1_800_000_000_i64;
    let clock = ManualClock::at(now_ts);
    let sleeper = RecordingSleeper::advancing(Arc::clone(&clock));
    let governor = RateLimitGovernor::new(
        GovernorConfig {
            mutation_spacing: Duration::ZERO,
            token_scope_ttl: Duration::from_secs(7200),
            max_token_scopes: 4,
            ..GovernorConfig::default()
        },
        Arc::clone(&clock) as Arc<dyn foreman_github::Clock>,
        Arc::clone(&sleeper) as Arc<dyn foreman_github::Sleeper>,
    );

    let inst_scope = AuthScope::from_installation_id(999);
    let mut hdrs = HeaderMap::new();
    hdrs.insert("x-ratelimit-limit", "5000".parse().unwrap());
    hdrs.insert("x-ratelimit-remaining", "4500".parse().unwrap());
    hdrs.insert(
        "x-ratelimit-reset",
        format!("{}", now_ts + 3600).parse().unwrap(),
    );
    governor.record_response_headers(&inst_scope, RateLimitBucket::Core, &hdrs);

    let mut tok_scopes = Vec::new();
    for i in 0..8 {
        let s = AuthScope::from_token(&SecretString::from(format!("ghs_rot_{i}")));
        governor.record_response_headers(&s, RateLimitBucket::Core, &hdrs);
        tok_scopes.push(s);
        clock.advance(Duration::from_secs(10));
    }

    let snap = governor.snapshot();
    let tok_count = snap.scopes.keys().filter(|k| k.starts_with("tok:")).count();
    assert_eq!(
        tok_count, 4,
        "tok:* scopes must be capped at max_token_scopes"
    );
    assert!(
        snap.scopes.contains_key(inst_scope.as_str()),
        "installation scope must never be evicted by tok:* cap"
    );
    for old in &tok_scopes[..4] {
        assert!(!snap.scopes.contains_key(old.as_str()));
    }
    for recent in &tok_scopes[4..] {
        assert!(snap.scopes.contains_key(recent.as_str()));
    }

    clock.advance(Duration::from_secs(7201));
    let fresh = AuthScope::from_token(&SecretString::from("ghs_rot_fresh"));
    governor.record_response_headers(&fresh, RateLimitBucket::Core, &hdrs);

    let snap_after_ttl = governor.snapshot();
    let remaining_tok: Vec<&String> = snap_after_ttl
        .scopes
        .keys()
        .filter(|k| k.starts_with("tok:"))
        .collect();
    assert_eq!(remaining_tok, vec![fresh.as_str()]);
    assert!(snap_after_ttl.scopes.contains_key(inst_scope.as_str()));
}

#[tokio::test]
async fn active_secondary_backoff_and_mutation_gate_survive_token_scope_eviction() {
    let now_ts = 1_800_000_000_i64;
    let clock = ManualClock::at(now_ts);
    let sleeper = RecordingSleeper::advancing(Arc::clone(&clock));
    let governor = RateLimitGovernor::new(
        GovernorConfig {
            mutation_spacing: Duration::from_secs(30),
            token_scope_ttl: Duration::from_secs(60),
            max_token_scopes: 2,
            ..GovernorConfig::default()
        },
        Arc::clone(&clock) as Arc<dyn foreman_github::Clock>,
        Arc::clone(&sleeper) as Arc<dyn foreman_github::Sleeper>,
    );

    let gated_scope = AuthScope::from_token(&SecretString::from("ghs_gated_secondary"));
    governor.record_secondary_limit(
        &gated_scope,
        RateLimitBucket::Core,
        Some(Duration::from_secs(600)),
    );

    let mut hdrs = HeaderMap::new();
    hdrs.insert("x-ratelimit-limit", "5000".parse().unwrap());
    hdrs.insert("x-ratelimit-remaining", "4999".parse().unwrap());
    hdrs.insert(
        "x-ratelimit-reset",
        format!("{}", now_ts + 3600).parse().unwrap(),
    );
    for i in 0..6 {
        clock.advance(Duration::from_secs(1));
        let other = AuthScope::from_token(&SecretString::from(format!("ghs_pressure_{i}")));
        governor.record_response_headers(&other, RateLimitBucket::Core, &hdrs);
    }

    clock.advance(Duration::from_secs(120));
    let trigger = AuthScope::from_token(&SecretString::from("ghs_ttl_trigger"));
    governor.record_response_headers(&trigger, RateLimitBucket::Core, &hdrs);

    let snap = governor.snapshot();
    assert!(
        snap.scopes.contains_key(gated_scope.as_str()),
        "tok:* scope with active retry_until > now must never be evicted by capacity or TTL"
    );

    let permit = governor
        .acquire(&gated_scope, RateLimitBucket::Core, Priority::Normal, false)
        .await
        .expect("acquire after sleeping secondary gate");
    permit.release();
    assert_eq!(sleeper.recorded(), vec![Duration::from_secs(474)]);
}

#[test]
fn parse_retry_after_accepts_delta_seconds_and_all_rfc9110_http_date_formats() {
    use chrono::TimeZone as _;

    let now = chrono::Utc
        .with_ymd_and_hms(1994, 11, 6, 8, 48, 37)
        .single()
        .unwrap();

    for (raw, expected) in [
        ("45", Some(Duration::from_secs(45))),
        (
            "Sun, 06 Nov 1994 08:49:37 GMT",
            Some(Duration::from_secs(60)),
        ),
        (
            "Sunday, 06-Nov-94 08:49:37 GMT",
            Some(Duration::from_secs(60)),
        ),
        ("Sun Nov  6 08:49:37 1994", Some(Duration::from_secs(60))),
        ("Sun, 06 Nov 1994 08:48:00 GMT", Some(Duration::ZERO)),
        ("not-a-date", None),
    ] {
        let mut hdrs = HeaderMap::new();
        hdrs.insert("retry-after", raw.parse().unwrap());
        assert_eq!(
            RateLimitGovernor::parse_retry_after(&hdrs, now),
            expected,
            "raw={raw:?}"
        );
    }
}

#[tokio::test]
async fn installation_quota_and_pacing_are_shared_while_etag_cache_stays_isolated_across_explicit_and_minted_scopes()
 {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use common::test_rsa_keypair;
    use foreman_github::{
        AppCredentials, AppRole, AppTokenCache, CacheOutcome, InstallationTokenScope,
    };

    struct MintPairResponder {
        seq: AtomicUsize,
        expires_at: String,
    }
    impl Respond for MintPairResponder {
        fn respond(&self, _request: &Request) -> ResponseTemplate {
            let tok = if self.seq.fetch_add(1, Ordering::SeqCst) == 0 {
                "ghs_inst42_repo_a"
            } else {
                "ghs_inst42_repo_b"
            };
            ResponseTemplate::new(201)
                .set_body_json(json!({ "token": tok, "expires_at": self.expires_at }))
        }
    }

    struct RepoCheckResponder {
        reset_ts: i64,
    }
    impl Respond for RepoCheckResponder {
        fn respond(&self, request: &Request) -> ResponseTemplate {
            let auth = request
                .headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            let if_none_match = request
                .headers
                .get("if-none-match")
                .and_then(|v| v.to_str().ok());
            if auth == "Bearer ghs_inst42_repo_a" {
                ResponseTemplate::new(200)
                    .insert_header("etag", "\"etag-a\"")
                    .insert_header("x-ratelimit-resource", "core")
                    .insert_header("x-ratelimit-limit", "5000")
                    .insert_header("x-ratelimit-remaining", "200")
                    .insert_header("x-ratelimit-reset", format!("{}", self.reset_ts))
                    .set_body_json(json!({ "repo": "repo-a" }))
            } else {
                assert_eq!(
                    if_none_match, None,
                    "EtagCache must stay isolated per bearer token even when installation quota is shared"
                );
                ResponseTemplate::new(200)
                    .insert_header("etag", "\"etag-b\"")
                    .insert_header("x-ratelimit-resource", "core")
                    .insert_header("x-ratelimit-limit", "5000")
                    .insert_header("x-ratelimit-remaining", "199")
                    .insert_header("x-ratelimit-reset", format!("{}", self.reset_ts))
                    .set_body_json(json!({ "repo": "repo-b" }))
            }
        }
    }

    let kp = test_rsa_keypair();
    let now_ts = 1_800_000_000_i64;
    let reset_ts = now_ts + 3600;

    for explicit_scope in [true, false] {
        let server = MockServer::start().await;
        let clock = ManualClock::at(now_ts);
        let sleeper = RecordingSleeper::advancing(Arc::clone(&clock));

        Mock::given(method("GET"))
            .and(path("/repos/vulcancodehq/shared"))
            .respond_with(RepoCheckResponder { reset_ts })
            .expect(2)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/repos/vulcancodehq/repo-a/dispatches"))
            .respond_with(ResponseTemplate::new(204))
            .expect(if explicit_scope { 2 } else { 1 })
            .mount(&server)
            .await;

        let client = Arc::new(
            GitHubClient::builder()
                .api_base_url(server.uri())
                .clock(Arc::clone(&clock) as Arc<dyn foreman_github::Clock>)
                .sleeper(Arc::clone(&sleeper) as Arc<dyn foreman_github::Sleeper>)
                .governor_config(GovernorConfig {
                    mutation_spacing: Duration::from_secs(1),
                    ..GovernorConfig::default()
                })
                .build()
                .expect("build client"),
        );

        let (token_a, token_b, opts_norm, opts_crit) = if explicit_scope {
            let scope = AuthScope::from_installation_id(42);
            (
                SecretString::from("ghs_inst42_repo_a"),
                SecretString::from("ghs_inst42_repo_b"),
                RequestOptions::with_priority(Priority::Normal).quota_scope(scope.clone()),
                RequestOptions::with_priority(Priority::Critical).quota_scope(scope),
            )
        } else {
            Mock::given(method("POST"))
                .and(path("/app/installations/42/access_tokens"))
                .respond_with(MintPairResponder {
                    seq: AtomicUsize::new(0),
                    expires_at: (clock.current() + chrono::Duration::hours(1)).to_rfc3339(),
                })
                .expect(2)
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path("/graphql"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "data": { "updated": true }
                })))
                .expect(1)
                .mount(&server)
                .await;

            let cache = AppTokenCache::new(Arc::clone(&client));
            let creds = AppCredentials::new(AppRole::Lane, 303, kp.private_pem.clone());
            let ta = cache
                .get_token(
                    &creds,
                    42,
                    &InstallationTokenScope::default().with_repositories(["repo-a"]),
                )
                .await
                .unwrap()
                .token;
            let tb = cache
                .get_token(
                    &creds,
                    42,
                    &InstallationTokenScope::default().with_repositories(["repo-b"]),
                )
                .await
                .unwrap()
                .token;
            (
                ta,
                tb,
                RequestOptions::default(),
                RequestOptions::with_priority(Priority::Critical),
            )
        };

        let first: CacheOutcome<Value> = client
            .get_conditional(&token_a, "/repos/vulcancodehq/shared", opts_norm.clone())
            .await
            .unwrap();
        assert_eq!(first, CacheOutcome::Fresh(json!({ "repo": "repo-a" })));

        let err = client
            .get_conditional::<Value>(&token_b, "/repos/vulcancodehq/shared", opts_norm)
            .await
            .expect_err("token B must share installation 42 primary quota");
        assert!(matches!(
            err,
            GitHubError::RateLimited {
                bucket: RateLimitBucket::Core,
                priority: Priority::Normal,
                reason: RateLimitReason::ReserveThreshold {
                    remaining: 200,
                    reserve: 250
                },
                ..
            }
        ));

        let second: CacheOutcome<Value> = client
            .get_conditional(&token_b, "/repos/vulcancodehq/shared", opts_crit.clone())
            .await
            .unwrap();
        assert_eq!(second, CacheOutcome::Fresh(json!({ "repo": "repo-b" })));

        client
            .post_no_content(
                &token_a,
                "/repos/vulcancodehq/repo-a/dispatches",
                &json!({ "event_type": "a" }),
                opts_crit.clone(),
            )
            .await
            .unwrap();

        if explicit_scope {
            client
                .post_no_content(
                    &token_b,
                    "/repos/vulcancodehq/repo-a/dispatches",
                    &json!({ "event_type": "b" }),
                    opts_crit,
                )
                .await
                .unwrap();
        } else {
            let data: Value = client
                .graphql_mutation(
                    &token_b,
                    "mutation { updated }",
                    &json!({}),
                    RequestOptions::default(),
                )
                .await
                .unwrap();
            assert_eq!(data, json!({ "updated": true }));
        }
        assert_eq!(
            sleeper.recorded(),
            vec![Duration::from_secs(1)],
            "explicit_scope={explicit_scope}"
        );
    }
}
