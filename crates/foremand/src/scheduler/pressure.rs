use std::collections::VecDeque;
use std::sync::{Arc, MutexGuard};

use foreman_protocol::{PressureLevel, WatchEvent};
use foreman_runtime::{HostPressureProbe, HostPressureSnapshot};
use foreman_store::{DEFAULT_MAX_PRESSURE_SAMPLES, NewHostPressureSample, format_rfc3339_utc};
use tracing::warn;

use super::ResourceGovernor;
use crate::config::GovernorConfig;
use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};

pub(super) struct PressureTracker {
    latest: HostPressureSnapshot,
    pending: VecDeque<WatchEvent>,
    sampled_at_unix: i64,
    cpu_warn: CpuPressureBoundary,
    cpu_critical: CpuPressureBoundary,
}

#[derive(Default)]
struct CpuPressureBoundary {
    active: bool,
    confirming_polls: u32,
}

impl CpuPressureBoundary {
    fn observe(&mut self, ratio: f64, entry_threshold: f64, config: &GovernorConfig) {
        let next = ratio >= entry_threshold
            || (self.active && ratio > entry_threshold * config.cpu_load_recovery_ratio);
        if next == self.active {
            self.confirming_polls = 0;
            return;
        }
        self.confirming_polls += 1;
        if self.confirming_polls >= config.cpu_load_confirm_polls {
            self.active = next;
            self.confirming_polls = 0;
        }
    }
}

impl PressureTracker {
    pub(super) fn initial(
        probe: &dyn HostPressureProbe,
        config: &GovernorConfig,
        sampled_at_unix: i64,
    ) -> Self {
        let mut tracker = Self {
            latest: HostPressureSnapshot::synthetic(PressureLevel::Normal),
            pending: VecDeque::new(),
            sampled_at_unix,
            cpu_warn: CpuPressureBoundary::default(),
            cpu_critical: CpuPressureBoundary::default(),
        };
        if let Ok(snapshot) = probe.sample() {
            tracker.update(snapshot, config, sampled_at_unix);
        }
        tracker
    }

    fn reset_cpu_confirmation(&mut self) {
        self.cpu_warn.confirming_polls = 0;
        self.cpu_critical.confirming_polls = 0;
    }

    fn update(
        &mut self,
        mut snapshot: HostPressureSnapshot,
        config: &GovernorConfig,
        sampled_at_unix: i64,
    ) {
        snapshot.cpu_load_1m = snapshot
            .cpu_load_1m
            .filter(|load| load.is_finite() && *load >= 0.0);
        snapshot.cpu_cores = snapshot.cpu_cores.filter(|cores| *cores > 0);
        if let (Some(load), Some(cores)) = (snapshot.cpu_load_1m, snapshot.cpu_cores) {
            let ratio = load / f64::from(cores);
            self.cpu_warn
                .observe(ratio, config.cpu_load_warn_per_core, config);
            self.cpu_critical
                .observe(ratio, config.cpu_load_critical_per_core, config);
        } else {
            self.reset_cpu_confirmation();
        }
        let cpu_level = if self.cpu_critical.active {
            PressureLevel::Critical
        } else if self.cpu_warn.active {
            PressureLevel::Warn
        } else {
            PressureLevel::Normal
        };
        snapshot.level = snapshot.level.max(cpu_level);
        self.latest = snapshot;
        self.sampled_at_unix = sampled_at_unix;
    }

    fn record_transition(&mut self, previous_level: PressureLevel) {
        let current = &self.latest;
        if current.level == previous_level {
            return;
        }
        let reason = format!(
            "pressure transitioned {} -> {} (raw={})",
            previous_level.as_str(),
            current.level.as_str(),
            current.raw_level
        );
        self.pending.push_back(WatchEvent::HostPressureChanged {
            level: current.level,
            free_ratio: current.free_ratio(),
            swap_used_bytes: current.swap_used_bytes,
            reason: Some(reason),
            ts_unix: self.sampled_at_unix,
        });
    }
}

impl ResourceGovernor {
    /// Returns the latest cached [`HostPressureSnapshot`] and its sample timestamp (Unix seconds).
    pub fn current_pressure(&self) -> (HostPressureSnapshot, i64) {
        let guard = self.pressure.lock().unwrap_or_else(|e| e.into_inner());
        (guard.latest.clone(), guard.sampled_at_unix)
    }

    /// Returns the current cached [`PressureLevel`].
    pub fn pressure_level(&self) -> PressureLevel {
        self.pressure
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .latest
            .level
    }

    /// Returns `true` when speculative background work (such as delta catch-up sweeps) should be
    /// skipped to avoid adding host pressure.
    pub fn should_suppress_background_sync(&self) -> bool {
        matches!(
            self.pressure_level(),
            PressureLevel::Warn | PressureLevel::Critical
        )
    }

    /// Samples host pressure via the configured probe (offloaded via `spawn_blocking`
    /// so OS/procfs I/O never stalls Tokio workers), persists a bounded history row, and emits
    /// [`WatchEvent::HostPressureChanged`] on any [`PressureLevel`] transition. Events that could
    /// not be stored are kept, and a later poll emits them in order.
    pub async fn poll_pressure(&self, core: &DaemonCore) -> ForemandResult<HostPressureSnapshot> {
        let probe = Arc::clone(&self.probe);
        let sample = tokio::task::spawn_blocking(move || probe.sample())
            .await
            .map_err(|e| ForemandError::TaskJoin(format!("pressure probe task: {e}")))
            .and_then(|sample| sample.map_err(ForemandError::from));
        let now = self.clock.now_unix();

        let snap = {
            let mut guard = self.pressure.lock().unwrap_or_else(|e| e.into_inner());
            let snapshot = match sample {
                Ok(snapshot) => snapshot,
                Err(err) => {
                    guard.reset_cpu_confirmation();
                    return Err(err);
                }
            };
            let previous_level = guard.latest.level;
            guard.update(snapshot, &self.config, now);
            guard.record_transition(previous_level);
            guard.latest.clone()
        };

        if let Err(err) = self
            .store
            .record_host_pressure_sample(
                NewHostPressureSample {
                    sampled_at: format_rfc3339_utc(now),
                    level: snap.level,
                    total_bytes: snap.total_bytes,
                    available_bytes: snap.available_bytes,
                    swap_used_bytes: snap.swap_used_bytes,
                    raw_level: snap.raw_level,
                },
                DEFAULT_MAX_PRESSURE_SAMPLES,
            )
            .await
        {
            warn!(error = %err, "failed to persist host pressure sample");
        }

        self.emit_pending_transitions(core).await;
        Ok(snap)
    }

    async fn emit_pending_transitions(&self, core: &DaemonCore) {
        loop {
            let next = self.pressure_tracker().pending.pop_front();
            let Some(event) = next else {
                return;
            };
            if let Err(err) = core.emit_event(event.clone()).await {
                warn!(error = %err, "failed to emit HostPressureChanged event");
                self.pressure_tracker().pending.push_front(event);
                return;
            }
        }
    }

    fn pressure_tracker(&self) -> MutexGuard<'_, PressureTracker> {
        self.pressure.lock().unwrap_or_else(|e| e.into_inner())
    }
}
