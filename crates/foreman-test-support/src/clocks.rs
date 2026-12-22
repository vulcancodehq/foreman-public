//! Deterministic clocks implementing [`foreman_ipc::Clock`] without real wall-clock sleeps.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use foreman_ipc::Clock;

use crate::fixture;

/// Mutable atomic Unix-seconds clock for testing expiry and timestamp progression.
#[derive(Debug)]
pub struct AtomicClock(AtomicI64);

impl AtomicClock {
    pub fn new(unix: i64) -> Self {
        Self(AtomicI64::new(unix))
    }

    pub fn arc(unix: i64) -> Arc<Self> {
        Arc::new(Self::new(unix))
    }

    pub fn set(&self, unix: i64) {
        self.0.store(unix, Ordering::SeqCst);
    }

    pub fn advance(&self, secs: i64) {
        self.0.fetch_add(secs, Ordering::SeqCst);
    }

    pub fn get(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

impl Clock for AtomicClock {
    fn now_unix(&self) -> i64 {
        self.get()
    }
}

/// Immutable Unix-seconds clock.
#[derive(Debug, Clone, Copy)]
pub struct FixedClock(pub i64);

impl FixedClock {
    pub const fn new(unix: i64) -> Self {
        Self(unix)
    }

    pub fn arc(unix: i64) -> Arc<Self> {
        Arc::new(Self(unix))
    }
}

impl Clock for FixedClock {
    fn now_unix(&self) -> i64 {
        self.0
    }
}

/// Sub-second deterministic UTC clock with explicit [`Duration`] advancement.
#[derive(Debug)]
pub struct ManualClock {
    now: Mutex<DateTime<Utc>>,
}

impl ManualClock {
    pub fn at(timestamp_secs: i64) -> Arc<Self> {
        Arc::new(Self {
            now: Mutex::new(fixture(
                DateTime::from_timestamp(timestamp_secs, 0).ok_or(timestamp_secs),
                "invalid test clock timestamp",
            )),
        })
    }

    pub fn advance(&self, delta: Duration) {
        let mut guard = self.now.lock().unwrap_or_else(|e| e.into_inner());
        let chrono_delta = fixture(
            chrono::Duration::from_std(delta),
            "invalid test clock advance",
        );
        *guard += chrono_delta;
    }

    pub fn current(&self) -> DateTime<Utc> {
        *self.now.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Clock for ManualClock {
    fn now_unix(&self) -> i64 {
        self.current().timestamp()
    }

    fn now_utc(&self) -> DateTime<Utc> {
        self.current()
    }
}
