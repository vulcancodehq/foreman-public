//! Cross-platform host pressure probing and deterministic test doubles.

use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::Mutex;

use foreman_protocol::PressureLevel;
use nix::sys::statfs::statfs;

use crate::error::{RuntimeError, RuntimeResult};
use crate::lock_unpoisoned;

/// Point-in-time reading of host memory, VM pressure and CPU load.
#[derive(Debug, Clone, PartialEq)]
pub struct HostPressureSnapshot {
    pub level: PressureLevel,
    pub total_bytes: u64,
    pub available_bytes: u64,
    pub swap_used_bytes: u64,
    pub raw_level: i32,
    pub cpu_load_1m: Option<f64>,
    pub cpu_cores: Option<u32>,
}

/// Computes `available_bytes / total_bytes` clamped to `[0.0, 1.0]` (`0.0` when `total_bytes == 0`).
pub fn free_ratio(available_bytes: u64, total_bytes: u64) -> f64 {
    if total_bytes == 0 {
        return 0.0;
    }
    (available_bytes as f64 / total_bytes as f64).clamp(0.0, 1.0)
}

impl HostPressureSnapshot {
    /// Returns `available_bytes / total_bytes` clamped to `[0.0, 1.0]` (`0.0` when `total_bytes == 0`).
    pub fn free_ratio(&self) -> f64 {
        free_ratio(self.available_bytes, self.total_bytes)
    }

    /// Creates a synthetic snapshot with a target [`PressureLevel`] (convenient for tests).
    pub fn synthetic(level: PressureLevel) -> Self {
        let total_bytes: u64 = 36 * 1024 * 1024 * 1024;
        let (available_bytes, swap_used_bytes, raw_level) = match level {
            PressureLevel::Normal => (total_bytes / 2, 0, 1),
            PressureLevel::Warn => (total_bytes / 8, 2 * 1024 * 1024 * 1024, 2),
            PressureLevel::Critical => (total_bytes / 32, 8 * 1024 * 1024 * 1024, 4),
        };
        Self {
            level,
            total_bytes,
            available_bytes,
            swap_used_bytes,
            raw_level,
            cpu_load_1m: None,
            cpu_cores: None,
        }
    }
}

/// Classifies memory pressure from free memory ratio and swap consumption.
///
/// Used as the Linux `/proc/meminfo` classifier and as a fallback when macOS kernel
/// `kern.memorystatus_vm_pressure_level` is unavailable.
pub fn classify_pressure_ratio(
    free_ratio: f64,
    swap_used_bytes: u64,
    total_bytes: u64,
) -> PressureLevel {
    let swap_ratio = if total_bytes == 0 {
        0.0
    } else {
        swap_used_bytes as f64 / total_bytes as f64
    };
    if free_ratio < 0.08 || (free_ratio < 0.15 && swap_ratio >= 0.50) {
        PressureLevel::Critical
    } else if free_ratio < 0.18 || swap_ratio >= 0.35 {
        PressureLevel::Warn
    } else {
        PressureLevel::Normal
    }
}

/// Maps a [`PressureLevel`] to the canonical Darwin-style integer code (`1`/`2`/`4`).
pub const fn canonical_raw_level(level: PressureLevel) -> i32 {
    match level {
        PressureLevel::Normal => 1,
        PressureLevel::Warn => 2,
        PressureLevel::Critical => 4,
    }
}

/// Injectable host pressure probe.
pub trait HostPressureProbe: Send + Sync {
    fn sample(&self) -> Result<HostPressureSnapshot, RuntimeError>;
}

/// Samples memory and CPU load directly from the OS without subprocesses.
#[derive(Debug, Clone, Copy, Default)]
pub struct NativePressureProbe;

impl HostPressureProbe for NativePressureProbe {
    fn sample(&self) -> Result<HostPressureSnapshot, RuntimeError> {
        let snapshot = sample_memory_pressure()?;
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        let snapshot = HostPressureSnapshot {
            cpu_load_1m: sample_cpu_load_1m(),
            cpu_cores: std::thread::available_parallelism()
                .ok()
                .and_then(|cores| u32::try_from(cores.get()).ok()),
            ..snapshot
        };
        Ok(snapshot)
    }
}

fn sample_memory_pressure() -> RuntimeResult<HostPressureSnapshot> {
    #[cfg(target_os = "macos")]
    {
        crate::macos::pressure::sample_macos_pressure()
    }
    #[cfg(target_os = "linux")]
    {
        let content = std::fs::read_to_string("/proc/meminfo")?;
        parse_linux_proc_meminfo(&content)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        Ok(HostPressureSnapshot {
            level: PressureLevel::Normal,
            total_bytes: 0,
            available_bytes: 0,
            swap_used_bytes: 0,
            raw_level: canonical_raw_level(PressureLevel::Normal),
            cpu_load_1m: None,
            cpu_cores: None,
        })
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn sample_cpu_load_1m() -> Option<f64> {
    let mut load = 0.0;
    // SAFETY: `load` is writable storage for the one double requested from getloadavg.
    let sampled = unsafe { libc::getloadavg(&raw mut load, 1) };
    (sampled == 1 && load.is_finite() && load >= 0.0).then_some(load)
}

/// Mutable in-memory pressure probe for deterministic unit and integration testing.
#[derive(Debug)]
pub struct StaticPressureProbe {
    current: Mutex<HostPressureSnapshot>,
}

impl StaticPressureProbe {
    pub fn new(snapshot: HostPressureSnapshot) -> Self {
        Self {
            current: Mutex::new(snapshot),
        }
    }

    pub fn with_level(level: PressureLevel) -> Self {
        Self::new(HostPressureSnapshot::synthetic(level))
    }

    pub fn set(&self, snapshot: HostPressureSnapshot) {
        *lock_unpoisoned(&self.current) = snapshot;
    }

    pub fn set_level(&self, level: PressureLevel) {
        self.set(HostPressureSnapshot::synthetic(level));
    }
}

impl HostPressureProbe for StaticPressureProbe {
    fn sample(&self) -> Result<HostPressureSnapshot, RuntimeError> {
        Ok(lock_unpoisoned(&self.current).clone())
    }
}

/// Parses Linux `/proc/meminfo` text into a [`HostPressureSnapshot`].
///
/// Compiled on all platforms so table-driven unit tests run on both macOS and Linux.
pub fn parse_linux_proc_meminfo(content: &str) -> Result<HostPressureSnapshot, RuntimeError> {
    let mut mem_total_kb: Option<u64> = None;
    let mut mem_available_kb: Option<u64> = None;
    let mut mem_free_kb: u64 = 0;
    let mut buffers_kb: u64 = 0;
    let mut cached_kb: u64 = 0;
    let mut swap_total_kb: u64 = 0;
    let mut swap_free_kb: u64 = 0;

    for line in content.lines() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let Some(val) = rest
            .split_whitespace()
            .next()
            .and_then(|s| s.parse::<u64>().ok())
        else {
            continue;
        };
        match key.trim() {
            "MemTotal" => mem_total_kb = Some(val),
            "MemAvailable" => mem_available_kb = Some(val),
            "MemFree" => mem_free_kb = val,
            "Buffers" => buffers_kb = val,
            "Cached" => cached_kb = val,
            "SwapTotal" => swap_total_kb = val,
            "SwapFree" => swap_free_kb = val,
            _ => {}
        }
    }

    let total_kb = mem_total_kb
        .filter(|&v| v > 0)
        .ok_or_else(|| RuntimeError::InvalidConfig {
            reason: "/proc/meminfo missing positive MemTotal".to_owned(),
        })?;
    let total_bytes = total_kb.saturating_mul(1024);
    let avail_kb = mem_available_kb.unwrap_or_else(|| {
        mem_free_kb
            .saturating_add(buffers_kb)
            .saturating_add(cached_kb)
    });
    let available_bytes = avail_kb.saturating_mul(1024).min(total_bytes);
    let swap_used_bytes = swap_total_kb
        .saturating_sub(swap_free_kb)
        .saturating_mul(1024);
    let ratio = free_ratio(available_bytes, total_bytes);
    let level = classify_pressure_ratio(ratio, swap_used_bytes, total_bytes);

    Ok(HostPressureSnapshot {
        level,
        total_bytes,
        available_bytes,
        swap_used_bytes,
        raw_level: canonical_raw_level(level),
        cpu_load_1m: None,
        cpu_cores: None,
    })
}

/// Filesystem copy-on-write capability summary returned by [`probe_fs_cow`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FsCowInfo {
    /// OS filesystem type name (e.g., `"apfs"` on macOS, `"btrfs"`/`"xfs"`/`"ext4"` on Linux).
    pub fs_type: String,
    /// Whether the filesystem natively supports CoW cloning (`apfs` on macOS, reflink FS on Linux).
    pub cow_supported: bool,
}

/// Inspects the filesystem backing `path` via read-only `statfs(2)` (zero subprocesses, no writes)
/// and reports whether native CoW cloning (`clonefile(2)` on APFS / `FICLONE` on Linux) is supported.
pub fn probe_fs_cow(path: &Path) -> RuntimeResult<FsCowInfo> {
    if path.as_os_str().as_bytes().contains(&0) {
        return Err(RuntimeError::InvalidConfig {
            reason: format!("path {} contains a NUL byte", path.display()),
        });
    }
    let st = statfs(path).map_err(io::Error::from)?;
    #[cfg(target_os = "macos")]
    {
        let fs_type = st.filesystem_type_name().to_owned();
        let cow_supported = fs_type.eq_ignore_ascii_case("apfs");
        Ok(FsCowInfo {
            fs_type,
            cow_supported,
        })
    }
    #[cfg(target_os = "linux")]
    {
        use nix::sys::statfs::{BTRFS_SUPER_MAGIC, EXT4_SUPER_MAGIC, FsType, TMPFS_MAGIC};

        const XFS: FsType = FsType(0x5846_5342);
        const BCACHEFS: FsType = FsType(0xca45_1a4e_u128 as _);
        let (fs_type, cow_supported) = match st.filesystem_type() {
            BTRFS_SUPER_MAGIC => ("btrfs".to_owned(), true),
            XFS => ("xfs".to_owned(), true),
            BCACHEFS => ("bcachefs".to_owned(), true),
            EXT4_SUPER_MAGIC => ("ext4".to_owned(), false),
            TMPFS_MAGIC => ("tmpfs".to_owned(), false),
            FsType(other) => (
                format!("0x{:x}", other as u128 & u128::from(u32::MAX)),
                false,
            ),
        };
        Ok(FsCowInfo {
            fs_type,
            cow_supported,
        })
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = st;
        Ok(FsCowInfo {
            fs_type: "unknown".to_owned(),
            cow_supported: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_proc_meminfo_parser_table() {
        let cases = [
            (
                "normal_with_memavailable",
                "MemTotal:       36700160 kB\nMemFree:         4000000 kB\nMemAvailable:   18350080 kB\nSwapTotal:       4194304 kB\nSwapFree:        4194304 kB\n",
                PressureLevel::Normal,
                36_700_160u64 * 1024,
                18_350_080u64 * 1024,
                0u64,
            ),
            (
                "warn_low_available",
                "MemTotal:       10000000 kB\nMemAvailable:    1200000 kB\nSwapTotal:       2000000 kB\nSwapFree:        1500000 kB\n",
                PressureLevel::Warn,
                10_000_000u64 * 1024,
                1_200_000u64 * 1024,
                500_000u64 * 1024,
            ),
            (
                "critical_very_low_available",
                "MemTotal:       10000000 kB\nMemAvailable:     500000 kB\nSwapTotal:       4000000 kB\nSwapFree:        1000000 kB\n",
                PressureLevel::Critical,
                10_000_000u64 * 1024,
                500_000u64 * 1024,
                3_000_000u64 * 1024,
            ),
            (
                "fallback_without_memavailable",
                "MemTotal:       10000000 kB\nMemFree:         2000000 kB\nBuffers:         1000000 kB\nCached:          2000000 kB\nSwapTotal:             0 kB\nSwapFree:              0 kB\n",
                PressureLevel::Normal,
                10_000_000u64 * 1024,
                5_000_000u64 * 1024,
                0u64,
            ),
            (
                "critical_heavy_swap_with_moderate_free",
                "MemTotal:       10000000 kB\nMemAvailable:    1200000 kB\nSwapTotal:       6000000 kB\nSwapFree:         500000 kB\n",
                PressureLevel::Critical,
                10_000_000u64 * 1024,
                1_200_000u64 * 1024,
                5_500_000u64 * 1024,
            ),
        ];

        for (label, input, expected_level, exp_total, exp_avail, exp_swap) in cases {
            let snap = parse_linux_proc_meminfo(input)
                .unwrap_or_else(|e| panic!("case {label} failed: {e}"));
            assert_eq!(snap.level, expected_level, "case {label}");
            assert_eq!(snap.total_bytes, exp_total, "case {label}");
            assert_eq!(snap.available_bytes, exp_avail, "case {label}");
            assert_eq!(snap.swap_used_bytes, exp_swap, "case {label}");
        }

        assert!(parse_linux_proc_meminfo("MemFree: 1000 kB\n").is_err());
        assert!(parse_linux_proc_meminfo("MemTotal: 0 kB\n").is_err());
    }

    #[test]
    fn native_probe_returns_sane_host_snapshot() {
        let snap = NativePressureProbe.sample().unwrap();
        assert!(snap.total_bytes > 0, "host total RAM must be non-zero");
        assert!(snap.available_bytes <= snap.total_bytes);
        let ratio = snap.free_ratio();
        assert!((0.0..=1.0).contains(&ratio));
        assert!(
            snap.cpu_load_1m
                .is_some_and(|load| load.is_finite() && load >= 0.0)
        );
        assert!(snap.cpu_cores.is_some_and(|cores| cores > 0));
    }
}
