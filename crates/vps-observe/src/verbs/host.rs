use std::collections::HashMap;
use std::fs;
use std::path::Path;

use nix::sys::statvfs::statvfs;
use serde::Serialize;

use crate::config::RuntimeConfig;
use crate::error::ObserveError;
use crate::host_config::TargetConfig;

#[derive(Serialize)]
pub(super) struct Health {
    cpu: Cpu,
    memory: Memory,
    load: [f64; 3],
    uptime_secs: f64,
    disk: Disk,
    /// Absent while the guest does not run.
    guest: Option<Guest>,
}

/// Clock ticks since boot, summed over all processors.
#[derive(Serialize)]
struct Cpu {
    count: usize,
    user: u64,
    nice: u64,
    system: u64,
    idle: u64,
    iowait: u64,
}

#[derive(Serialize)]
struct Memory {
    total_kib: u64,
    available_kib: u64,
    swap_total_kib: u64,
    swap_free_kib: u64,
}

#[derive(Serialize)]
struct Disk {
    total_bytes: u64,
    available_bytes: u64,
}

#[derive(Serialize)]
struct Guest {
    memory_current_bytes: u64,
    /// Absent without a limit.
    memory_max_bytes: Option<u64>,
    cpu_usage_usec: u64,
    pids_current: u64,
}

pub(super) fn health(
    config: &RuntimeConfig,
    target: &TargetConfig,
) -> Result<Health, ObserveError> {
    read(config, target).ok_or(ObserveError::UnsupportedHost)
}

fn read(config: &RuntimeConfig, target: &TargetConfig) -> Option<Health> {
    let proc = |name: &str| fs::read_to_string(config.proc_root.join(name)).ok();
    Some(Health {
        cpu: cpu(&proc("stat")?)?,
        memory: memory(&proc("meminfo")?)?,
        load: load(&proc("loadavg")?)?,
        uptime_secs: proc("uptime")?.split_whitespace().next()?.parse().ok()?,
        disk: disk(&config.disk_root)?,
        guest: guest(&target.guest_cgroup()),
    })
}

fn cpu(stat: &str) -> Option<Cpu> {
    let is_processor = |line: &&str| {
        line.strip_prefix("cpu")
            .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
    };
    let total = stat.lines().find_map(|line| line.strip_prefix("cpu "))?;
    let mut ticks = total.split_whitespace().map_while(|n| n.parse().ok());
    Some(Cpu {
        count: stat.lines().filter(is_processor).count(),
        user: ticks.next()?,
        nice: ticks.next()?,
        system: ticks.next()?,
        idle: ticks.next()?,
        iowait: ticks.next()?,
    })
}

fn memory(meminfo: &str) -> Option<Memory> {
    let sizes: HashMap<&str, u64> = meminfo
        .lines()
        .filter_map(|line| {
            let (key, rest) = line.split_once(':')?;
            Some((key, rest.split_whitespace().next()?.parse().ok()?))
        })
        .collect();
    let size = |key: &str| sizes.get(key).copied();
    Some(Memory {
        total_kib: size("MemTotal")?,
        available_kib: size("MemAvailable")?,
        swap_total_kib: size("SwapTotal")?,
        swap_free_kib: size("SwapFree")?,
    })
}

fn load(loadavg: &str) -> Option<[f64; 3]> {
    let mut averages = loadavg.split_whitespace().map_while(|n| n.parse().ok());
    Some([averages.next()?, averages.next()?, averages.next()?])
}

fn disk(root: &Path) -> Option<Disk> {
    let stat = statvfs(root).ok()?;
    let bytes = |blocks: u128| u64::try_from(blocks * u128::from(stat.fragment_size())).ok();
    Some(Disk {
        total_bytes: bytes(u128::from(stat.blocks()))?,
        available_bytes: bytes(u128::from(stat.blocks_available()))?,
    })
}

fn guest(cgroup: &Path) -> Option<Guest> {
    let file = |name: &str| fs::read_to_string(cgroup.join(name)).ok();
    let number = |name: &str| file(name)?.trim().parse().ok();
    let cpu = file("cpu.stat")?;
    let usage = cpu
        .lines()
        .find_map(|line| line.strip_prefix("usage_usec "))?;
    Some(Guest {
        memory_current_bytes: number("memory.current")?,
        memory_max_bytes: number("memory.max"),
        cpu_usage_usec: usage.trim().parse().ok()?,
        pids_current: number("pids.current")?,
    })
}
