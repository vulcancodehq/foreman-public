//! Zero-subprocess macOS VM pressure and memory statistics probe using
//! `sysctlbyname(3)` and Mach `host_statistics64`.

use std::ffi::CStr;
use std::io;
use std::mem::{MaybeUninit, size_of};
use std::ptr;
use std::sync::OnceLock;

use foreman_protocol::PressureLevel;
use nix::unistd::{SysconfVar, sysconf};

use crate::error::RuntimeError;
use crate::pressure::{HostPressureSnapshot, classify_pressure_ratio, free_ratio};

const SYSCTL_VM_PRESSURE: &CStr = c"kern.memorystatus_vm_pressure_level";
const SYSCTL_HW_MEMSIZE: &CStr = c"hw.memsize";
const SYSCTL_HW_PAGESIZE: &CStr = c"hw.pagesize";
const SYSCTL_VM_SWAPUSAGE: &CStr = c"vm.swapusage";

/// Maps macOS `kern.memorystatus_vm_pressure_level` (`1` = Normal, `2` = Warn, `4` = Critical)
/// into [`PressureLevel`], failing safe on unexpected values.
pub const fn map_macos_vm_pressure_level(raw: i32) -> PressureLevel {
    match raw {
        1 => PressureLevel::Normal,
        2 | 3 => PressureLevel::Warn,
        4.. => PressureLevel::Critical,
        ..=0 => PressureLevel::Warn,
    }
}

#[expect(deprecated, reason = "mach_host_self is a stable libSystem API")]
fn mach_host_port() -> libc::mach_port_t {
    static HOST_PORT: OnceLock<libc::mach_port_t> = OnceLock::new();
    // SAFETY: `mach_host_self()` returns the Mach host send right; caching it once per process
    // avoids accumulating send-right reference counts across periodic polls.
    *HOST_PORT.get_or_init(|| unsafe { libc::mach_host_self() })
}

fn sysctl_read<const N: usize>(name: &CStr) -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    let mut len = bytes.len();
    // SAFETY: The name is NUL-terminated, and the kernel may write up to `len` bytes to `bytes`.
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            bytes.as_mut_ptr().cast(),
            &mut len,
            ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    if len != N {
        return Err(io::Error::other(format!(
            "sysctl {name:?} returned {len} bytes, expected {N}"
        )));
    }
    Ok(bytes)
}

fn host_page_size() -> io::Result<u64> {
    if let Ok(Some(ps)) = sysconf(SysconfVar::PAGE_SIZE)
        && ps > 0
    {
        return Ok(ps as u64);
    }
    let fallback = u32::from_ne_bytes(sysctl_read(SYSCTL_HW_PAGESIZE)?);
    if fallback == 0 {
        return Err(io::Error::other("hw.pagesize returned 0"));
    }
    Ok(u64::from(fallback))
}

fn read_swap_used_bytes() -> io::Result<u64> {
    const OFFSET: usize = std::mem::offset_of!(libc::xsw_usage, xsu_used);
    let swap = sysctl_read::<{ size_of::<libc::xsw_usage>() }>(SYSCTL_VM_SWAPUSAGE)?;
    let mut used = [0; size_of::<u64>()];
    used.copy_from_slice(&swap[OFFSET..OFFSET + size_of::<u64>()]);
    Ok(u64::from_ne_bytes(used))
}

fn read_vm_statistics64() -> io::Result<libc::vm_statistics64> {
    let mut stats = MaybeUninit::<libc::vm_statistics64>::zeroed();
    let mut count = libc::HOST_VM_INFO64_COUNT;
    // SAFETY: `stats` is zero-initialized with capacity `HOST_VM_INFO64_COUNT` integers;
    // XNU populates `count` integers (at least REV0 containing free/inactive/purgeable counts).
    let kr = unsafe {
        libc::host_statistics64(
            mach_host_port(),
            libc::HOST_VM_INFO64,
            stats.as_mut_ptr().cast::<libc::integer_t>(),
            &mut count,
        )
    };
    if kr != libc::KERN_SUCCESS {
        return Err(io::Error::other(format!(
            "host_statistics64(HOST_VM_INFO64) failed with kern_return_t={kr}"
        )));
    }
    // SAFETY: Zero-initialized buffer populated by XNU; all fields are plain integer types.
    Ok(unsafe { stats.assume_init() })
}

/// Samples macOS VM pressure level, physical RAM, available pages (`free + inactive + purgeable`),
/// and swap usage with zero subprocesses.
pub fn sample_macos_pressure() -> Result<HostPressureSnapshot, RuntimeError> {
    let total_bytes = u64::from_ne_bytes(sysctl_read(SYSCTL_HW_MEMSIZE)?);
    let page_size = host_page_size()?;
    let stats = read_vm_statistics64()?;

    // Read fields by value (never by reference) because `vm_statistics64` is `#[repr(packed(8))]`.
    let free_pages = u64::from(stats.free_count);
    let inactive_pages = u64::from(stats.inactive_count);
    let purgeable_pages = u64::from(stats.purgeable_count);
    let available_bytes = free_pages
        .saturating_add(inactive_pages)
        .saturating_add(purgeable_pages)
        .saturating_mul(page_size)
        .min(total_bytes);

    let swap_used_bytes = read_swap_used_bytes().unwrap_or(0);

    let (raw_level, level) = match sysctl_read(SYSCTL_VM_PRESSURE).map(i32::from_ne_bytes) {
        Ok(raw) => (raw, map_macos_vm_pressure_level(raw)),
        Err(_) => {
            let ratio = free_ratio(available_bytes, total_bytes);
            (
                0,
                classify_pressure_ratio(ratio, swap_used_bytes, total_bytes),
            )
        }
    };

    Ok(HostPressureSnapshot {
        level,
        total_bytes,
        available_bytes,
        swap_used_bytes,
        raw_level,
        cpu_load_1m: None,
        cpu_cores: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_macos_vm_pressure_levels_and_probes_live_host() {
        assert_eq!(map_macos_vm_pressure_level(1), PressureLevel::Normal);
        assert_eq!(map_macos_vm_pressure_level(2), PressureLevel::Warn);
        assert_eq!(map_macos_vm_pressure_level(3), PressureLevel::Warn);
        assert_eq!(map_macos_vm_pressure_level(4), PressureLevel::Critical);
        assert_eq!(map_macos_vm_pressure_level(8), PressureLevel::Critical);
        assert_eq!(map_macos_vm_pressure_level(0), PressureLevel::Warn);
        assert_eq!(map_macos_vm_pressure_level(-1), PressureLevel::Warn);

        let snap = sample_macos_pressure().unwrap();
        assert!(snap.total_bytes > 0);
        assert!(snap.available_bytes <= snap.total_bytes);
        assert!(matches!(
            snap.level,
            PressureLevel::Normal | PressureLevel::Warn | PressureLevel::Critical
        ));
    }
}
