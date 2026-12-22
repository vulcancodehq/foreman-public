use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use foreman_github::{Clock, Sleeper};
use http::{HeaderMap, HeaderValue};

pub use foreman_test_support::test_rsa_keypair;

pub fn quota_headers(resource: &str, limit: u32, remaining: u32, reset_ts: i64) -> HeaderMap {
    let mut map = HeaderMap::new();
    map.insert(
        "x-ratelimit-resource",
        HeaderValue::from_str(resource).expect("valid resource header"),
    );
    map.insert("x-ratelimit-limit", HeaderValue::from(limit));
    map.insert("x-ratelimit-remaining", HeaderValue::from(remaining));
    map.insert("x-ratelimit-reset", HeaderValue::from(reset_ts));
    map
}

/// Deterministic manual UTC clock implementing [`foreman_github::Clock`], backed by
/// [`foreman_test_support::ManualClock`].
#[derive(Debug)]
pub struct ManualClock(Arc<foreman_test_support::ManualClock>);

impl ManualClock {
    pub fn at(timestamp_secs: i64) -> Arc<Self> {
        Arc::new(Self(foreman_test_support::ManualClock::at(timestamp_secs)))
    }

    pub fn advance(&self, delta: Duration) {
        self.0.advance(delta);
    }

    pub fn current(&self) -> DateTime<Utc> {
        self.0.current()
    }
}

impl Clock for ManualClock {
    fn now(&self) -> DateTime<Utc> {
        self.0.current()
    }
}

/// Advances the clock as soon as a sleep is requested.
#[derive(Debug)]
pub struct RecordingSleeper {
    clock: Arc<ManualClock>,
    sleeps: Mutex<Vec<Duration>>,
}

impl RecordingSleeper {
    pub fn advancing(clock: Arc<ManualClock>) -> Arc<Self> {
        Arc::new(Self {
            clock,
            sleeps: Mutex::new(Vec::new()),
        })
    }

    pub fn recorded(&self) -> Vec<Duration> {
        self.sleeps
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl Sleeper for RecordingSleeper {
    fn sleep(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        self.sleeps
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(duration);
        self.clock.advance(duration);
        Box::pin(std::future::ready(()))
    }
}
