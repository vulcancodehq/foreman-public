//! Native RSS measurement, exact latency percentiles, and soak exit-gate reporting.

use foreman_protocol::PressureLevel;
use foreman_runtime::HostPressureSnapshot;
use serde::{Deserialize, Serialize};

/// Strict SLA ceiling for RSS sampled before teardown (`120 MiB`).
pub const MAX_SCAFFOLDING_RSS_BYTES: u64 = 120 * 1024 * 1024;

/// Non-strict debug/shared-CI ceiling for scaffolding RSS (`512 MiB`).
pub const RELAXED_SCAFFOLDING_RSS_BYTES: u64 = 512 * 1024 * 1024;

/// Strict SLA ceiling for concurrent Unix-socket RPC p99 latency (`100 ms`).
pub const MAX_RPC_P99_US: u64 = 100_000;

/// Non-strict debug/shared-CI ceiling for RPC p99 latency (`2,000 ms`).
pub const RELAXED_RPC_P99_US: u64 = 2_000_000;

/// Strict SLA ceiling for the slowest conflict wake after a churn push (`2,000 ms`).
pub const MAX_CONFLICT_WAKE_MS: u64 = 2_000;

/// Non-strict debug/shared-CI ceiling for conflict-wake latency (`15,000 ms`).
pub const RELAXED_CONFLICT_WAKE_MS: u64 = 15_000;

/// Returns the current process's live resident set size (RSS) in bytes using zero subprocesses.
///
/// - On macOS: Mach `task_info(mach_task_self(), MACH_TASK_BASIC_INFO, ...)`
///   (`mach_task_basic_info::resident_size`, true live RSS rather than `ru_maxrss`).
/// - On Linux: parses `/proc/self/statm` field 1 (`resident` pages) multiplied by
///   `sysconf(_SC_PAGESIZE)`.
/// - On other platforms: returns `None`.
pub fn current_process_rss_bytes() -> Option<u64> {
    #[cfg(target_os = "macos")]
    {
        sample_macos_rss_bytes()
    }
    #[cfg(target_os = "linux")]
    {
        sample_linux_rss_bytes()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

#[cfg(target_os = "macos")]
#[expect(
    deprecated,
    reason = "mach_task_self and task_info are stable libSystem APIs"
)]
fn sample_macos_rss_bytes() -> Option<u64> {
    use std::mem::MaybeUninit;

    let mut info = MaybeUninit::<libc::mach_task_basic_info>::zeroed();
    let mut count = libc::MACH_TASK_BASIC_INFO_COUNT;
    // SAFETY: `info` is zero-initialized with capacity `MACH_TASK_BASIC_INFO_COUNT` integers;
    // `mach_task_self()` returns the current task port and `task_info` writes into `info`.
    let kr = unsafe {
        libc::task_info(
            libc::mach_task_self(),
            libc::MACH_TASK_BASIC_INFO,
            info.as_mut_ptr().cast::<libc::integer_t>(),
            &mut count,
        )
    };
    if kr != libc::KERN_SUCCESS {
        return None;
    }
    // SAFETY: XNU populated `mach_task_basic_info`; read `resident_size` by value because
    // the struct is `#[repr(packed(4))]`.
    let info = unsafe { info.assume_init() };
    let rss: u64 = info.resident_size;
    (rss > 0).then_some(rss)
}

#[cfg(target_os = "linux")]
fn sample_linux_rss_bytes() -> Option<u64> {
    // SAFETY: `sysconf(_SC_PAGESIZE)` is thread-safe and has no pointer arguments.
    let raw_ps = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let page_size = u64::try_from(raw_ps).ok().filter(|&v| v > 0)?;
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    parse_linux_statm_rss_bytes(&statm, page_size).filter(|&v| v > 0)
}

/// Parses Linux `/proc/self/statm` (`size resident shared text lib data dt`) field 1 (`resident`
/// pages) and multiplies by `page_size_bytes`.
///
/// Compiled unconditionally on all OSes so unit tests run on macOS and Linux alike.
pub fn parse_linux_statm_rss_bytes(statm: &str, page_size_bytes: u64) -> Option<u64> {
    if page_size_bytes == 0 {
        return None;
    }
    let resident_pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    resident_pages.checked_mul(page_size_bytes)
}

/// Exact latency summary computed over a sorted vector of microsecond durations.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct LatencyStats {
    pub count: usize,
    pub min_us: u64,
    pub p50_us: u64,
    pub p95_us: u64,
    pub p99_us: u64,
    pub max_us: u64,
}

impl LatencyStats {
    /// Computes exact nearest-rank `min`, `p50`, `p95`, `p99`, and `max` over `samples` (in `us`).
    pub fn from_samples(samples: &[u64]) -> Self {
        if samples.is_empty() {
            return Self::default();
        }
        let mut sorted = samples.to_vec();
        sorted.sort_unstable();
        let n = sorted.len();
        Self {
            count: n,
            min_us: sorted[0],
            p50_us: percentile_sorted(&sorted, 50, 100),
            p95_us: percentile_sorted(&sorted, 95, 100),
            p99_us: percentile_sorted(&sorted, 99, 100),
            max_us: sorted[n - 1],
        }
    }
}

fn percentile_sorted(sorted: &[u64], num: usize, den: usize) -> u64 {
    let n = sorted.len();
    let rank = n.saturating_mul(num).div_ceil(den);
    let idx = rank.saturating_sub(1).min(n - 1);
    sorted[idx]
}

/// Individual exit-gate pass/fail verdict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateResult {
    pub name: String,
    pub passed: bool,
    pub observed: String,
    pub threshold: String,
}

/// Serializable summary of the host memory/VM pressure reading captured at peak load.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostPressureSummary {
    pub level: PressureLevel,
    pub total_bytes: u64,
    pub available_bytes: u64,
    pub swap_used_bytes: u64,
    pub free_ratio: f64,
}

impl From<HostPressureSnapshot> for HostPressureSummary {
    fn from(snap: HostPressureSnapshot) -> Self {
        let free_ratio = snap.free_ratio();
        Self {
            level: snap.level,
            total_bytes: snap.total_bytes,
            available_bytes: snap.available_bytes,
            swap_used_bytes: snap.swap_used_bytes,
            free_ratio,
        }
    }
}

/// Typed end-to-end report emitted by `foreman-bench`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BenchReport {
    pub passed: bool,
    pub strict_slas: bool,
    pub duration_ms: u64,
    pub repos_count: usize,
    pub lanes_target: usize,
    pub total_active_issues_peak: u32,
    pub active_coding_lanes_peak: u32,
    pub max_active_coding_cap: u32,
    pub unique_port_bases_observed: usize,
    pub build_jobs_completed: usize,
    pub max_concurrent_build_slots: usize,
    pub max_builds_cap: u32,
    pub churn_pushes_completed: usize,
    pub conflict_wake_latency: LatencyStats,
    pub max_conflict_wake_ms: u64,
    pub disjoint_false_conflicts: usize,
    pub rpc_requests_completed: usize,
    pub rpc_latency: LatencyStats,
    pub sqlite_lock_errors: usize,
    pub scaffolding_rss_bytes: Option<u64>,
    pub pressure: HostPressureSummary,
    pub leaked_ports: usize,
    pub leaked_build_slots: usize,
    pub gates: Vec<GateResult>,
}

/// Threshold overrides used when evaluating [`BenchReport`] exit gates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GateThresholds {
    pub max_scaffolding_rss_bytes: u64,
    pub max_rpc_p99_us: u64,
    pub max_conflict_wake_ms: u64,
    pub enforce_pressure_gate: bool,
    pub min_active_issues_peak: u32,
    pub max_active_coding_cap: u32,
    pub max_builds_cap: u32,
    pub expected_churn_pushes: usize,
    pub expected_build_jobs: usize,
    pub expected_rpc_requests: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GateWorkload {
    pub churn_pushes: usize,
    pub build_jobs: usize,
    pub rpc_requests: usize,
}

impl GateThresholds {
    /// Returns strict SLA thresholds or relaxed debug/CI timing, RSS, and pressure ceilings
    /// while keeping all structural, concurrency, leak, and correctness invariants strictly enforced.
    pub fn for_run(
        strict_slas: bool,
        lanes: usize,
        max_active_coding: u32,
        max_builds: u32,
        workload: GateWorkload,
    ) -> Self {
        Self {
            max_scaffolding_rss_bytes: if strict_slas {
                MAX_SCAFFOLDING_RSS_BYTES
            } else {
                RELAXED_SCAFFOLDING_RSS_BYTES
            },
            max_rpc_p99_us: if strict_slas {
                MAX_RPC_P99_US
            } else {
                RELAXED_RPC_P99_US
            },
            max_conflict_wake_ms: if strict_slas {
                MAX_CONFLICT_WAKE_MS
            } else {
                RELAXED_CONFLICT_WAKE_MS
            },
            enforce_pressure_gate: strict_slas,
            min_active_issues_peak: u32::try_from(lanes).unwrap_or(u32::MAX),
            max_active_coding_cap: max_active_coding,
            max_builds_cap: max_builds,
            expected_churn_pushes: workload.churn_pushes,
            expected_build_jobs: workload.build_jobs,
            expected_rpc_requests: workload.rpc_requests,
        }
    }
}

impl BenchReport {
    /// Evaluates exit gates against `thresholds`, populating `self.gates` and
    /// `self.passed`.
    pub fn evaluate_gates(&mut self, t: GateThresholds) {
        let mut gates = Vec::with_capacity(10);
        let mut push = |name: &str, passed: bool, observed: String, threshold: String| {
            gates.push(GateResult {
                name: name.to_owned(),
                passed,
                observed,
                threshold,
            });
        };

        self.timing_gates(t, &mut push);
        push(
            "sqlite_lock_errors",
            self.sqlite_lock_errors == 0,
            self.sqlite_lock_errors.to_string(),
            "== 0".to_owned(),
        );
        push(
            "pressure_level",
            !t.enforce_pressure_gate || self.pressure.level != PressureLevel::Critical,
            format!(
                "{} (free={:.1}%, swap={:.1} MiB)",
                self.pressure.level,
                self.pressure.free_ratio * 100.0,
                self.pressure.swap_used_bytes as f64 / 1_048_576.0
            ),
            if t.enforce_pressure_gate {
                "!= critical".to_owned()
            } else {
                "advisory (non-strict)".to_owned()
            },
        );
        for (name, count) in [
            ("leaked_ports", self.leaked_ports),
            ("leaked_build_slots", self.leaked_build_slots),
        ] {
            push(name, count == 0, count.to_string(), "== 0".to_owned());
        }
        let min_expected_slots = (t.max_builds_cap as usize).min(t.expected_build_jobs);
        push(
            "max_concurrent_build_slots",
            t.expected_build_jobs > 0
                && self.build_jobs_completed == t.expected_build_jobs
                && self.max_concurrent_build_slots >= min_expected_slots
                && self.max_concurrent_build_slots <= t.max_builds_cap as usize,
            format!(
                "{} (completed={})",
                self.max_concurrent_build_slots, self.build_jobs_completed
            ),
            format!(
                "{min_expected_slots}..={} (completed={})",
                t.max_builds_cap, t.expected_build_jobs
            ),
        );
        push(
            "disjoint_false_conflicts",
            self.disjoint_false_conflicts == 0,
            self.disjoint_false_conflicts.to_string(),
            "== 0".to_owned(),
        );
        push(
            "total_active_issues_peak",
            self.total_active_issues_peak > 0
                && self.total_active_issues_peak >= t.min_active_issues_peak
                && self.active_coding_lanes_peak > 0
                && self.active_coding_lanes_peak <= t.max_active_coding_cap,
            format!(
                "active={} coding_peak={}",
                self.total_active_issues_peak, self.active_coding_lanes_peak
            ),
            format!(
                ">= {} && 0 < coding_peak <= {}",
                t.min_active_issues_peak, t.max_active_coding_cap
            ),
        );

        self.passed = gates.iter().all(|g| g.passed);
        self.gates = gates;
    }

    fn timing_gates(&self, t: GateThresholds, mut push: impl FnMut(&str, bool, String, String)) {
        let (rss_ok, rss_obs) = match self.scaffolding_rss_bytes {
            Some(b) => (
                b > 0 && b < t.max_scaffolding_rss_bytes,
                format!("{:.2} MiB ({b} B)", b as f64 / 1_048_576.0),
            ),
            None => (false, "unavailable".to_owned()),
        };
        push(
            "scaffolding_rss_bytes",
            rss_ok,
            rss_obs,
            format!(
                "0 < rss < {:.0} MiB ({} B)",
                t.max_scaffolding_rss_bytes as f64 / 1_048_576.0,
                t.max_scaffolding_rss_bytes
            ),
        );
        push(
            "rpc_latency_p99",
            t.expected_rpc_requests > 0
                && self.rpc_requests_completed == t.expected_rpc_requests
                && self.rpc_latency.count == t.expected_rpc_requests
                && self.rpc_latency.p99_us < t.max_rpc_p99_us,
            format!(
                "{:.2} ms ({} us, n={})",
                self.rpc_latency.p99_us as f64 / 1000.0,
                self.rpc_latency.p99_us,
                self.rpc_requests_completed
            ),
            format!(
                "< {:.0} ms ({} us, n={})",
                t.max_rpc_p99_us as f64 / 1000.0,
                t.max_rpc_p99_us,
                t.expected_rpc_requests
            ),
        );
        push(
            "conflict_wake_latency",
            t.expected_churn_pushes > 0
                && self.churn_pushes_completed == t.expected_churn_pushes
                && self.conflict_wake_latency.count == t.expected_churn_pushes
                && self.max_conflict_wake_ms < t.max_conflict_wake_ms,
            format!(
                "max={} ms (p50={:.2} ms, n={})",
                self.max_conflict_wake_ms,
                self.conflict_wake_latency.p50_us as f64 / 1000.0,
                self.churn_pushes_completed
            ),
            format!(
                "< {} ms (n={})",
                t.max_conflict_wake_ms, t.expected_churn_pushes
            ),
        );
    }

    /// Formats a concise multi-line human-readable summary of metrics and exit gates.
    pub fn render_human(&self) -> String {
        use std::fmt::Write;
        let rss = self.scaffolding_rss_bytes.map_or_else(
            || "unavailable".to_owned(),
            |b| format!("{:.2} MiB", b as f64 / 1_048_576.0),
        );
        let mut out = format!(
            "foreman-bench: {} (strict_slas={}, duration={}ms, repos={}, lanes={})\n\
             \x20 lanes: peak_active={} peak_coding={}/{} unique_ports={}\n\
             \x20 builds: completed={} peak_slots={}/{} leaked={}\n\
             \x20 rpc: n={} p50={:.2}ms p95={:.2}ms p99={:.2}ms max={:.2}ms sqlite_locks={}\n\
             \x20 conflict_wake: pushes={} p50={:.2}ms max={}ms false_conflicts={}\n\
             \x20 host: rss={rss} pressure={} free={:.1}% swap={:.1} MiB leaked_ports={}\n\
             \x20 gates:\n",
            if self.passed { "PASS" } else { "FAIL" },
            self.strict_slas,
            self.duration_ms,
            self.repos_count,
            self.lanes_target,
            self.total_active_issues_peak,
            self.active_coding_lanes_peak,
            self.max_active_coding_cap,
            self.unique_port_bases_observed,
            self.build_jobs_completed,
            self.max_concurrent_build_slots,
            self.max_builds_cap,
            self.leaked_build_slots,
            self.rpc_requests_completed,
            self.rpc_latency.p50_us as f64 / 1000.0,
            self.rpc_latency.p95_us as f64 / 1000.0,
            self.rpc_latency.p99_us as f64 / 1000.0,
            self.rpc_latency.max_us as f64 / 1000.0,
            self.sqlite_lock_errors,
            self.churn_pushes_completed,
            self.conflict_wake_latency.p50_us as f64 / 1000.0,
            self.max_conflict_wake_ms,
            self.disjoint_false_conflicts,
            self.pressure.level,
            self.pressure.free_ratio * 100.0,
            self.pressure.swap_used_bytes as f64 / 1_048_576.0,
            self.leaked_ports,
        );
        for g in &self.gates {
            let _ = writeln!(
                out,
                "    [{}] {}: {} (threshold: {})",
                if g.passed { "PASS" } else { "FAIL" },
                g.name,
                g.observed,
                g.threshold,
            );
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_statm_parser_handles_valid_and_malformed_inputs() {
        let cases = [
            (
                "standard_4k",
                "123456 8192 2048 100 0 4096 0\n",
                4096u64,
                Some(8192 * 4096),
            ),
            (
                "arm64_64k",
                "5000 1000 500 50 0 800 0",
                65_536u64,
                Some(1000 * 65_536),
            ),
            ("zero_pages", "100 0 0 0 0 0 0", 4096u64, Some(0)),
            ("zero_page_size", "100 50 10 1 0 1 0", 0u64, None),
            ("missing_field", "100", 4096u64, None),
            ("empty", "", 4096u64, None),
            ("non_numeric", "100 abc 10 1 0 1 0", 4096u64, None),
            (
                "overflow",
                "100 18446744073709551615 0 0 0 0 0",
                4096u64,
                None,
            ),
        ];
        for (label, input, ps, expected) in cases {
            assert_eq!(
                parse_linux_statm_rss_bytes(input, ps),
                expected,
                "case {label}"
            );
        }
    }

    #[test]
    fn native_rss_returns_positive_live_bytes() {
        let rss = current_process_rss_bytes().expect("macOS/Linux RSS must be available");
        assert!(rss > 0, "live process RSS must be non-zero");
        assert!(
            rss < 2 * 1024 * 1024 * 1024,
            "unit test process RSS sanity bound: {rss}"
        );
    }

    #[test]
    fn latency_stats_exact_percentiles() {
        assert_eq!(LatencyStats::from_samples(&[]), LatencyStats::default());

        let single = LatencyStats::from_samples(&[42]);
        assert_eq!(
            single,
            LatencyStats {
                count: 1,
                min_us: 42,
                p50_us: 42,
                p95_us: 42,
                p99_us: 42,
                max_us: 42,
            }
        );

        let samples: Vec<u64> = (1..=200).rev().collect();
        let stats = LatencyStats::from_samples(&samples);
        assert_eq!(
            stats,
            LatencyStats {
                count: 200,
                min_us: 1,
                p50_us: 100,
                p95_us: 190,
                p99_us: 198,
                max_us: 200,
            }
        );
    }

    #[test]
    fn bench_report_gate_evaluation_enforces_slas() {
        let mut report = BenchReport {
            passed: false,
            strict_slas: true,
            duration_ms: 1500,
            repos_count: 8,
            lanes_target: 30,
            total_active_issues_peak: 30,
            active_coding_lanes_peak: 14,
            max_active_coding_cap: 14,
            unique_port_bases_observed: 30,
            build_jobs_completed: 18,
            max_concurrent_build_slots: 6,
            max_builds_cap: 6,
            churn_pushes_completed: 4,
            conflict_wake_latency: LatencyStats::from_samples(&[
                100_000, 150_000, 200_000, 250_000,
            ]),
            max_conflict_wake_ms: 250,
            disjoint_false_conflicts: 0,
            rpc_requests_completed: 200,
            rpc_latency: LatencyStats::from_samples(&vec![1_200; 200]),
            sqlite_lock_errors: 0,
            scaffolding_rss_bytes: Some(32 * 1024 * 1024),
            pressure: HostPressureSummary::from(HostPressureSnapshot::synthetic(
                PressureLevel::Normal,
            )),
            leaked_ports: 0,
            leaked_build_slots: 0,
            gates: Vec::new(),
        };
        let workload = GateWorkload {
            churn_pushes: 4,
            build_jobs: 18,
            rpc_requests: 200,
        };
        let thresholds = GateThresholds::for_run(true, 30, 14, 6, workload);
        report.evaluate_gates(thresholds);
        assert!(report.passed, "clean report must pass: {report:?}");

        report.scaffolding_rss_bytes = Some(MAX_SCAFFOLDING_RSS_BYTES + 1);
        report.evaluate_gates(thresholds);
        assert!(!report.passed);
        assert!(
            report
                .gates
                .iter()
                .any(|g| g.name == "scaffolding_rss_bytes" && !g.passed)
        );
        report.pressure =
            HostPressureSummary::from(HostPressureSnapshot::synthetic(PressureLevel::Critical));
        let relaxed = GateThresholds::for_run(false, 30, 14, 6, workload);
        report.evaluate_gates(relaxed);
        assert!(
            report.passed,
            "relaxed CI thresholds should tolerate 120MiB+1 debug RSS and ambient Critical pressure"
        );

        report.max_concurrent_build_slots = 1;
        report.evaluate_gates(relaxed);
        assert!(!report.passed);
        assert!(
            report
                .gates
                .iter()
                .any(|g| g.name == "max_concurrent_build_slots" && !g.passed)
        );
    }
}
