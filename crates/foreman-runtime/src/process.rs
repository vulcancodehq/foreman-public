//! Cross-platform POSIX process helpers: wait-status decoding, start-time identity
//! verification, process-group discovery and signaling (direct and `SudoOnce`),
//! clean environment construction, and `pre_exec` session/privilege isolation.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use foreman_protocol::{FOREMAN_LANE_CAP_ENV, LaneExitOutcome, models::CLAUDE_CODE_TMPDIR_ENV};
use nix::errno::Errno;
use nix::sys::signal::{Signal, kill, killpg};
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
use nix::unistd::{Pid, getpgrp};
#[cfg(not(target_os = "macos"))]
use nix::unistd::{SysconfVar, sysconf};

use crate::error::RuntimeError;
use crate::ports::PortLease;
use crate::runtime::{
    PrivilegeStrategy, ProcessIdentity, SignalAuthority, SpawnSpec, SudoSignalAuthority,
    validate_non_root_user,
};
use crate::seatbelt::apply_lane_shell_env;
#[cfg(target_os = "macos")]
use crate::seatbelt::{SANDBOX_EXEC_BIN_PATH, render_seatbelt_profile};

/// Default path to the system `sudo` binary used by [`PrivilegeStrategy::SudoOnce`].
pub const SUDO_BIN_PATH: &str = "/usr/bin/sudo";

const ENV_BIN_PATH: &str = "/usr/bin/env";

/// Target process or process group for POSIX signaling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalTarget {
    ProcessGroup(u32),
    Process(u32),
}

/// Parsed subset of Linux `/proc/<pid>/stat` fields needed for identity and liveness checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinuxProcStat {
    pub state: char,
    pub pgrp: u32,
    pub starttime_ticks: u64,
}

impl LinuxProcStat {
    /// Returns `true` when the kernel reports a zombie (`Z`) or dead (`X`/`x`) process state.
    pub const fn is_terminated_state(self) -> bool {
        matches!(self.state, 'Z' | 'X' | 'x')
    }
}

/// Decodes a POSIX raw `waitpid` / `kqueue` `NOTE_EXITSTATUS` status integer into
/// [`LaneExitOutcome`].
pub fn decode_wait_status(status: i32) -> LaneExitOutcome {
    if libc::WIFEXITED(status) {
        LaneExitOutcome::Exited {
            code: libc::WEXITSTATUS(status),
        }
    } else if libc::WIFSIGNALED(status) {
        LaneExitOutcome::Signaled {
            signal: libc::WTERMSIG(status),
        }
    } else {
        LaneExitOutcome::Unknown
    }
}

pub(crate) fn child_exited_unreaped(pid: Pid) -> nix::Result<bool> {
    child_exit_unreaped(pid).map(|outcome| outcome.is_some())
}

pub(crate) fn child_exit_unreaped(pid: Pid) -> nix::Result<Option<LaneExitOutcome>> {
    loop {
        match poll_child_exit(pid) {
            Err(Errno::EINTR) => continue,
            result => return result,
        }
    }
}

fn poll_child_exit(pid: Pid) -> nix::Result<Option<LaneExitOutcome>> {
    // SAFETY: A zeroed siginfo_t is valid. waitid writes at most one siginfo_t and
    // the child payload is accessed only for a returned SIGCHLD notification.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        Errno::result(libc::waitid(
            libc::P_PID,
            pid.as_raw() as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOWAIT | libc::WNOHANG,
        ))?;
        if info.si_signo != libc::SIGCHLD {
            return Ok(None);
        }
        #[cfg(target_os = "linux")]
        let (exited_pid, status) = (info.si_pid(), info.si_status());
        #[cfg(not(target_os = "linux"))]
        let (exited_pid, status) = (info.si_pid, info.si_status);
        Ok((exited_pid == pid.as_raw()).then_some(match info.si_code {
            libc::CLD_EXITED => LaneExitOutcome::Exited { code: status },
            libc::CLD_KILLED | libc::CLD_DUMPED => LaneExitOutcome::Signaled { signal: status },
            _ => LaneExitOutcome::Unknown,
        }))
    }
}

pub(crate) fn reap_child(
    pid: Pid,
    flags: Option<WaitPidFlag>,
) -> nix::Result<Option<LaneExitOutcome>> {
    let status = loop {
        match waitpid(pid, flags) {
            Err(Errno::EINTR) => continue,
            result => break result?,
        }
    };
    Ok(match status {
        WaitStatus::Exited(_, code) => Some(LaneExitOutcome::Exited { code }),
        WaitStatus::Signaled(_, signal, _) => Some(LaneExitOutcome::Signaled {
            signal: signal as i32,
        }),
        WaitStatus::StillAlive => None,
        _ => Some(LaneExitOutcome::Unknown),
    })
}

/// Maps supported POSIX signal numbers to canonical signal names for `kill(1)` / helpers.
pub fn signal_name(signal: i32) -> Result<&'static str, RuntimeError> {
    match signal {
        libc::SIGTERM => Ok("TERM"),
        libc::SIGKILL => Ok("KILL"),
        libc::SIGINT => Ok("INT"),
        libc::SIGHUP => Ok("HUP"),
        other => Err(RuntimeError::InvalidConfig {
            reason: format!("unsupported signal number {other} for delegated signaling"),
        }),
    }
}

/// Parses process `state` (field 3), `pgrp` (field 5), and `starttime` (field 22, ticks
/// since boot) from a Linux `/proc/<pid>/stat` line.
///
/// Correctly handles process `comm` names containing spaces or nested parentheses by
/// splitting after the final `')'`.
pub fn parse_linux_proc_stat(stat: &str) -> Option<LinuxProcStat> {
    let rparen = stat.rfind(')')?;
    let after_comm = stat.get(rparen + 1..)?;
    let mut fields = after_comm.split_whitespace();
    let state_tok = fields.next()?;
    let mut state_chars = state_tok.chars();
    let state = state_chars.next()?;
    if state_chars.next().is_some() {
        return None;
    }
    let _ppid = fields.next()?;
    let pgrp_i32 = fields.next()?.parse::<i32>().ok()?;
    let pgrp = u32::try_from(pgrp_i32).unwrap_or(0);
    // Remaining iterator begins at index 3 (session); index 19 (field 22) is 16 hops ahead.
    let starttime_ticks = fields.nth(16)?.parse::<u64>().ok()?;
    Some(LinuxProcStat {
        state,
        pgrp,
        starttime_ticks,
    })
}

/// Parses field 22 (`starttime`, clock ticks since boot) from a Linux `/proc/<pid>/stat` line.
pub fn parse_linux_proc_stat_starttime_ticks(stat: &str) -> Option<u64> {
    parse_linux_proc_stat(stat).map(|parsed| parsed.starttime_ticks)
}

#[cfg(target_os = "macos")]
mod darwin_proc {
    use super::*;

    /// Darwin `SZOMB` state from `<sys/proc.h>`.
    pub const DARWIN_SZOMB: libc::c_char = 5;
    /// Darwin `P_WEXIT` flag from `<sys/proc.h>`, set while a process exits.
    pub const DARWIN_P_WEXIT: libc::c_int = 0x2000;

    /// ABI-compatible layout of 64-bit Darwin `struct kinfo_proc` (648 bytes).
    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct KinfoProcRaw {
        pub p_starttime: libc::timeval, // offset 0..16
        _pad1: [u8; 16],                // offset 16..32
        pub p_flag: libc::c_int,        // offset 32..36
        pub p_stat: libc::c_char,       // offset 36
        _pad2: [u8; 3],                 // offset 37..40
        pub p_pid: libc::pid_t,         // offset 40..44
        _pad3a: [u8; 376],              // offset 44..420
        pub e_uid: libc::uid_t,         // offset 420..424 (kp_eproc.e_ucred.cr_uid)
        _pad3b: [u8; 140],              // offset 424..564
        pub e_pgid: libc::pid_t,        // offset 564..568
        _pad4: [u8; 80],                // offset 568..648
    }

    impl KinfoProcRaw {
        pub fn is_exiting(&self) -> bool {
            self.p_stat == DARWIN_SZOMB || self.p_flag & DARWIN_P_WEXIT != 0
        }

        pub fn zeroed() -> Self {
            Self {
                p_starttime: libc::timeval {
                    tv_sec: 0,
                    tv_usec: 0,
                },
                _pad1: [0; 16],
                p_flag: 0,
                p_stat: 0,
                _pad2: [0; 3],
                p_pid: 0,
                _pad3a: [0; 376],
                e_uid: 0,
                _pad3b: [0; 140],
                e_pgid: 0,
                _pad4: [0; 80],
            }
        }
    }

    const _: () = {
        assert!(std::mem::size_of::<KinfoProcRaw>() == 648);
        assert!(std::mem::offset_of!(KinfoProcRaw, p_starttime) == 0);
        assert!(std::mem::offset_of!(KinfoProcRaw, p_flag) == 32);
        assert!(std::mem::offset_of!(KinfoProcRaw, p_stat) == 36);
        assert!(std::mem::offset_of!(KinfoProcRaw, p_pid) == 40);
        assert!(std::mem::offset_of!(KinfoProcRaw, e_uid) == 420);
        assert!(std::mem::offset_of!(KinfoProcRaw, e_pgid) == 564);
    };

    pub fn timeval_to_ns(tv: libc::timeval) -> u64 {
        let sec = u64::try_from(tv.tv_sec).unwrap_or(0);
        let usec = u64::try_from(tv.tv_usec).unwrap_or(0);
        sec.saturating_mul(1_000_000_000)
            .saturating_add(usec.saturating_mul(1_000))
    }

    fn query_kinfo(
        mib: &mut [libc::c_int; 4],
        out: Option<&mut [KinfoProcRaw]>,
    ) -> io::Result<usize> {
        let (out_ptr, mut size) = match out {
            Some(entries) => (entries.as_mut_ptr().cast(), std::mem::size_of_val(entries)),
            None => (std::ptr::null_mut(), 0),
        };
        // SAFETY: The MIB and length pointers are valid. The output is null for a size query,
        // or a mutable slice of integer fields with space for `size` bytes.
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                mib.len() as libc::c_uint,
                out_ptr,
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc == 0 {
            Ok(size)
        } else {
            Err(io::Error::last_os_error())
        }
    }

    pub fn query_pid(pid: u32) -> Result<KinfoProcRaw, RuntimeError> {
        if pid == 0 || i32::try_from(pid).is_err() {
            return Err(RuntimeError::ProcessNotFound { pid });
        }
        let mut mib = [
            libc::CTL_KERN,
            libc::KERN_PROC,
            libc::KERN_PROC_PID,
            pid as libc::c_int,
        ];
        let mut buf = KinfoProcRaw::zeroed();
        match query_kinfo(&mut mib, Some(std::slice::from_mut(&mut buf))) {
            Ok(size) if size == std::mem::size_of::<KinfoProcRaw>() => Ok(buf),
            Ok(0) => Err(RuntimeError::ProcessNotFound { pid }),
            Ok(_) => Err(RuntimeError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                "KERN_PROC_PID returned an incomplete process record",
            ))),
            Err(err) if err.raw_os_error() == Some(libc::ESRCH) => {
                Err(RuntimeError::ProcessNotFound { pid })
            }
            Err(err) => Err(RuntimeError::Io(err)),
        }
    }

    pub fn query_pgrp(pgid: u32) -> Result<Vec<KinfoProcRaw>, RuntimeError> {
        if pgid <= 1 || i32::try_from(pgid).is_err() {
            return Ok(Vec::new());
        }
        let mut mib = [
            libc::CTL_KERN,
            libc::KERN_PROC,
            libc::KERN_PROC_PGRP,
            pgid as libc::c_int,
        ];
        read_process_group(|out| query_kinfo(&mut mib, out)).map_err(RuntimeError::Io)
    }

    fn read_process_group(
        mut query: impl FnMut(Option<&mut [KinfoProcRaw]>) -> io::Result<usize>,
    ) -> io::Result<Vec<KinfoProcRaw>> {
        let entry_size = std::mem::size_of::<KinfoProcRaw>();
        let mut retries = 3;
        loop {
            let result = query(None).and_then(|estimated_bytes| {
                if estimated_bytes == 0 {
                    return Ok(Vec::new());
                }
                let capacity = estimated_bytes.div_ceil(entry_size) + 8;
                let mut entries = vec![KinfoProcRaw::zeroed(); capacity];
                let bytes = query(Some(&mut entries))?;
                if !bytes.is_multiple_of(entry_size) || bytes / entry_size > capacity {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "KERN_PROC_PGRP returned invalid process records",
                    ));
                }
                entries.truncate(bytes / entry_size);
                Ok(entries)
            });
            match result {
                Err(err) if err.raw_os_error() == Some(libc::ENOMEM) && retries > 0 => retries -= 1,
                Err(err) if err.raw_os_error() == Some(libc::ESRCH) => return Ok(Vec::new()),
                result => return result,
            }
        }
    }

    #[cfg(test)]
    #[test]
    fn process_group_query_surfaces_persistent_enomem() {
        for fail_on_fetch in [false, true] {
            let result = read_process_group(|out| {
                if out.is_some() == fail_on_fetch {
                    Err(io::Error::from_raw_os_error(libc::ENOMEM))
                } else {
                    Ok(std::mem::size_of::<KinfoProcRaw>())
                }
            });
            assert!(matches!(result, Err(err) if err.raw_os_error() == Some(libc::ENOMEM)));
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn linux_clk_tck_hz() -> Result<u64, RuntimeError> {
    sysconf(SysconfVar::CLK_TCK)
        .map_err(io::Error::from)?
        .and_then(|ticks| u64::try_from(ticks).ok())
        .filter(|&v| v > 0)
        .ok_or_else(|| {
            RuntimeError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid _SC_CLK_TCK value from sysconf",
            ))
        })
}

#[cfg(not(target_os = "macos"))]
fn linux_ticks_to_ns(ticks: u64, hz: u64) -> u64 {
    let ns = (u128::from(ticks) * 1_000_000_000u128) / u128::from(hz);
    u64::try_from(ns).unwrap_or(u64::MAX)
}

#[cfg(not(target_os = "macos"))]
fn read_linux_proc_stat(pid: u32) -> Result<LinuxProcStat, RuntimeError> {
    if pid == 0 || i32::try_from(pid).is_err() {
        return Err(RuntimeError::ProcessNotFound { pid });
    }
    let path = format!("/proc/{pid}/stat");
    let stat = match std::fs::read_to_string(&path) {
        Ok(content) => content,
        Err(err)
            if err.kind() == io::ErrorKind::NotFound || err.raw_os_error() == Some(libc::ESRCH) =>
        {
            return Err(RuntimeError::ProcessNotFound { pid });
        }
        Err(err) => return Err(RuntimeError::Io(err)),
    };
    parse_linux_proc_stat(&stat).ok_or_else(|| {
        RuntimeError::Io(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unable to parse /proc/{pid}/stat"),
        ))
    })
}

#[derive(Debug, Clone, Copy)]
struct ProcInfo {
    pid: u32,
    pgid: u32,
    start_time_ns: u64,
    is_terminated: bool,
}

#[cfg(target_os = "macos")]
fn query_proc_info(pid: u32) -> Result<ProcInfo, RuntimeError> {
    let info = darwin_proc::query_pid(pid)?;
    Ok(ProcInfo {
        pid,
        pgid: u32::try_from(info.e_pgid).unwrap_or(0),
        start_time_ns: darwin_proc::timeval_to_ns(info.p_starttime),
        is_terminated: info.p_stat == darwin_proc::DARWIN_SZOMB,
    })
}

#[cfg(not(target_os = "macos"))]
fn query_proc_info(pid: u32) -> Result<ProcInfo, RuntimeError> {
    let parsed = read_linux_proc_stat(pid)?;
    let hz = linux_clk_tck_hz()?;
    Ok(ProcInfo {
        pid,
        pgid: parsed.pgrp,
        start_time_ns: linux_ticks_to_ns(parsed.starttime_ticks, hz),
        is_terminated: parsed.is_terminated_state(),
    })
}

#[cfg(target_os = "macos")]
fn list_raw_pgid_entries(pgid: u32) -> Result<Vec<ProcInfo>, RuntimeError> {
    Ok(darwin_proc::query_pgrp(pgid)?
        .into_iter()
        .filter_map(|entry| {
            let pid = u32::try_from(entry.p_pid).ok()?;
            Some(ProcInfo {
                pid,
                pgid: u32::try_from(entry.e_pgid).unwrap_or(0),
                start_time_ns: darwin_proc::timeval_to_ns(entry.p_starttime),
                is_terminated: entry.p_stat == darwin_proc::DARWIN_SZOMB,
            })
        })
        .collect())
}

#[cfg(not(target_os = "macos"))]
fn list_raw_pgid_entries(pgid: u32) -> Result<Vec<ProcInfo>, RuntimeError> {
    let self_pid = std::process::id();
    let hz = linux_clk_tck_hz()?;
    let mut out = Vec::new();
    for entry in std::fs::read_dir("/proc")
        .map_err(RuntimeError::Io)?
        .flatten()
    {
        let Some(Ok(pid)) = entry.file_name().to_str().map(str::parse::<u32>) else {
            continue;
        };
        if pid <= 1 || pid == self_pid {
            continue;
        }
        let Ok(parsed) = read_linux_proc_stat(pid) else {
            continue;
        };
        if parsed.pgrp != pgid {
            continue;
        }
        out.push(ProcInfo {
            pid,
            pgid: parsed.pgrp,
            start_time_ns: linux_ticks_to_ns(parsed.starttime_ticks, hz),
            is_terminated: parsed.is_terminated_state(),
        });
    }
    Ok(out)
}

/// Queries the kernel start timestamp (nanoseconds) for `pid`, including freshly exited
/// unreaped children during initial `spawn()` registration.
pub fn process_start_time_ns(pid: u32) -> Result<u64, RuntimeError> {
    Ok(query_proc_info(pid)?.start_time_ns)
}

/// Queries the kernel start timestamp (nanoseconds) for a **live** (non-zombie, non-dead)
/// process, returning [`RuntimeError::ProcessNotFound`] if the process has already exited.
pub fn process_live_start_time_ns(pid: u32) -> Result<u64, RuntimeError> {
    let info = query_proc_info(pid)?;
    if info.is_terminated {
        return Err(RuntimeError::ProcessNotFound { pid });
    }
    Ok(info.start_time_ns)
}

/// Lists all live (non-zombie, non-dead) processes currently belonging to `pgid` whose kernel
/// start timestamp is `>= min_start_time_ns`.
///
/// Never returns the current runtime process or scans the current runtime's own process group.
pub fn list_live_pgid_members(
    pgid: u32,
    min_start_time_ns: u64,
) -> Result<Vec<ProcessIdentity>, RuntimeError> {
    if pgid <= 1 || pgid == own_pgid() {
        return Ok(Vec::new());
    }
    let self_pid = std::process::id();
    // Allow small backward NTP wall-clock steps on Darwin `p_starttime` without skipping
    // legitimate descendants belonging to a verified live PGID.
    #[cfg(target_os = "macos")]
    let start_floor_ns = min_start_time_ns.saturating_sub(60 * 1_000_000_000);
    #[cfg(not(target_os = "macos"))]
    let start_floor_ns = min_start_time_ns;

    Ok(list_raw_pgid_entries(pgid)?
        .into_iter()
        .filter(|info| {
            !info.is_terminated
                && info.pid > 1
                && info.pid != self_pid
                && info.pgid == pgid
                && info.start_time_ns >= start_floor_ns
        })
        .map(|info| ProcessIdentity {
            pid: info.pid,
            pgid,
            start_time_ns: info.start_time_ns,
        })
        .collect())
}

pub(crate) fn own_pgid() -> u32 {
    u32::try_from(getpgrp().as_raw()).unwrap_or(0)
}

pub(crate) fn process_group_is_idle(pgid: u32) -> Result<bool, RuntimeError> {
    Ok(process_group_members_are_idle(
        pgid,
        &list_raw_pgid_entries(pgid)?,
    ))
}

fn process_group_members_are_idle(pgid: u32, members: &[ProcInfo]) -> bool {
    members
        .iter()
        .all(|member| member.pgid != pgid || member.is_terminated)
}

/// Captures live PGID members belonging to `leader`'s group excluding `leader.pid` itself.
///
/// Called while `leader` is still alive or held as an unreaped zombie so POSIX guarantees
/// its PGID cannot be reused during the scan.
pub(crate) fn snapshot_pgid_survivors_excluding(leader: ProcessIdentity) -> Vec<ProcessIdentity> {
    match list_live_pgid_members(leader.pgid, leader.start_time_ns) {
        Ok(mut members) => {
            members.retain(|member| member.pid != leader.pid);
            members
        }
        Err(err) => {
            tracing::warn!(pgid = leader.pgid, %err, "could not inspect process group at exit");
            Vec::new()
        }
    }
}

/// Verifies that `identity.pid` still refers to the same **live** process instantiation
/// recorded in `identity.start_time_ns`, returning [`RuntimeError::ProcessNotFound`] for
/// missing or zombie/dead processes and [`RuntimeError::PidReused`] on start-time mismatch.
pub fn verify_process_identity(identity: ProcessIdentity) -> Result<(), RuntimeError> {
    let actual_start_time_ns = process_live_start_time_ns(identity.pid)?;
    if actual_start_time_ns != identity.start_time_ns {
        return Err(RuntimeError::PidReused {
            pid: identity.pid,
            expected_start_time_ns: identity.start_time_ns,
            actual_start_time_ns,
        });
    }
    Ok(())
}

/// Verifies that `identity` is still alive with the same `start_time_ns` AND currently
/// belongs to `expected_pgid` in the kernel process table.
///
/// Used as a PGID continuity anchor so a survivor that called `setsid()` to leave
/// `expected_pgid` cannot prove that `expected_pgid` has never been recycled.
pub fn verify_process_in_pgid(identity: ProcessIdentity, expected_pgid: u32) -> bool {
    matches!(
        query_proc_info(identity.pid),
        Ok(info)
            if !info.is_terminated
                && info.start_time_ns == identity.start_time_ns
                && info.pgid == expected_pgid
    )
}

fn validate_signal_pid(pid: u32, label: &str) -> Result<(), RuntimeError> {
    if pid <= 1 || i32::try_from(pid).is_err() {
        return Err(RuntimeError::InvalidConfig {
            reason: format!("refusing to signal unsafe {label} {pid}"),
        });
    }
    Ok(())
}

/// Verifies `identity` against kernel metadata and delivers `signal` directly via `kill(2)`
/// to `-pgid`, falling back to `pid` (re-verified) if the process group no longer exists.
pub fn signal_process_group(identity: ProcessIdentity, signal: i32) -> Result<(), RuntimeError> {
    validate_signal_pid(identity.pid, "pid")?;
    verify_process_identity(identity)?;
    signal_verified_group(identity, signal)
}

fn signal_verified_group(identity: ProcessIdentity, signal: i32) -> Result<(), RuntimeError> {
    if identity.pgid > 1
        && identity.pgid != own_pgid()
        && let Ok(pgid_i32) = i32::try_from(identity.pgid)
    {
        match posix_signal(signal).and_then(|sig| killpg(Pid::from_raw(pgid_i32), sig)) {
            Ok(()) => return Ok(()),
            Err(Errno::ESRCH) => {}
            Err(err) if is_exited_group_denial(err, identity.pgid) => {
                return Err(RuntimeError::ProcessNotFound { pid: identity.pid });
            }
            Err(err) => return Err(signal_failed(identity, signal, err)),
        }
    }

    signal_direct_pid_only(identity, signal)
}

/// Returns `true` only when `err` is a macOS `killpg(2)` `EPERM` for a group with no live member.
///
/// macOS returns `EPERM`, not `ESRCH`, once every member of the group is a zombie or is still
/// exiting (`P_WEXIT`). An invalid `pgid` or a failed process-table scan returns `false`, as does
/// every other platform.
#[cfg(target_os = "macos")]
pub fn is_exited_group_denial(err: Errno, pgid: u32) -> bool {
    err == Errno::EPERM
        && pgid > 1
        && i32::try_from(pgid).is_ok()
        && scan_shows_group_exited(darwin_proc::query_pgrp(pgid))
}

#[cfg(target_os = "macos")]
fn scan_shows_group_exited(scan: Result<Vec<darwin_proc::KinfoProcRaw>, RuntimeError>) -> bool {
    scan.is_ok_and(|members| members.iter().all(darwin_proc::KinfoProcRaw::is_exiting))
}

/// Returns `false`: only macOS reports an exited process group as `EPERM`.
#[cfg(not(target_os = "macos"))]
pub fn is_exited_group_denial(_: Errno, _: u32) -> bool {
    false
}

/// Verifies `identity` and signals only `identity.pid` directly via `kill(2)`.
pub(crate) fn signal_direct_pid_only(
    identity: ProcessIdentity,
    signal: i32,
) -> Result<(), RuntimeError> {
    validate_signal_pid(identity.pid, "pid")?;
    verify_process_identity(identity)?;
    match posix_signal(signal).and_then(|sig| kill(Pid::from_raw(identity.pid as i32), sig)) {
        Ok(()) => Ok(()),
        Err(Errno::ESRCH) => Err(RuntimeError::ProcessNotFound { pid: identity.pid }),
        Err(err) => Err(signal_failed(identity, signal, err)),
    }
}

pub(crate) fn posix_signal(signal: i32) -> nix::Result<Option<Signal>> {
    if signal == 0 {
        Ok(None)
    } else {
        Signal::try_from(signal).map(Some)
    }
}

fn signal_failed(identity: ProcessIdentity, signal: i32, err: Errno) -> RuntimeError {
    RuntimeError::SignalFailed {
        pid: identity.pid,
        pgid: identity.pgid,
        signal,
        source: err.into(),
    }
}

/// Builds the non-interactive `sudo` command and argv used to signal a [`PrivilegeStrategy::SudoOnce`]
/// lane process or process group via `/usr/bin/env --` (matching `NOPASSWD: SETENV: /usr/bin/env`
/// sudoers rules), with validated signal names and `--` argument separation.
pub fn build_sudo_signal_argv(
    target_user: &str,
    authority: &SudoSignalAuthority,
    signal: i32,
    target: SignalTarget,
) -> Result<(PathBuf, Vec<OsString>), RuntimeError> {
    validate_non_root_user(target_user, "refusing to signal root via sudo")?;
    authority.validate()?;
    let sig_name = signal_name(signal)?;
    let target_arg = match target {
        SignalTarget::ProcessGroup(pgid) => {
            validate_signal_pid(pgid, "pgid")?;
            format!("-{pgid}")
        }
        SignalTarget::Process(pid) => {
            validate_signal_pid(pid, "pid")?;
            pid.to_string()
        }
    };

    let argv = vec![
        OsString::from("-n"),
        OsString::from("-u"),
        OsString::from(target_user),
        OsString::from("--"),
        OsString::from(ENV_BIN_PATH),
        OsString::from("--"),
        authority.binary_path().as_os_str().to_os_string(),
        OsString::from(format!("-{sig_name}")),
        OsString::from("--"),
        OsString::from(target_arg),
    ];
    Ok((PathBuf::from(SUDO_BIN_PATH), argv))
}

#[cfg(target_os = "macos")]
fn process_is_root_owned(id: ProcessIdentity) -> bool {
    darwin_proc::query_pid(id.pid).ok().is_some_and(|i| {
        i.p_stat != darwin_proc::DARWIN_SZOMB
            && darwin_proc::timeval_to_ns(i.p_starttime) == id.start_time_ns
            && i.e_uid == 0
    })
}

#[cfg(not(target_os = "macos"))]
fn process_is_root_owned(id: ProcessIdentity) -> bool {
    let Ok(s) = std::fs::read_to_string(format!("/proc/{}/status", id.pid)) else {
        return false;
    };
    let uid = s
        .lines()
        .find_map(|l| l.strip_prefix("Uid:"))
        .and_then(|r| r.split_whitespace().nth(1)?.parse::<u32>().ok());
    uid == Some(0) && verify_process_identity(id).is_ok()
}

fn is_sudo_stderr_error(stderr: &str) -> bool {
    stderr
        .to_ascii_lowercase()
        .lines()
        .any(|l| l.trim_start().starts_with("sudo:"))
}

/// Verifies `identity` and delivers `signal` to its process group (falling back to `pid`
/// only on `ProcessNotFound` for a non-root leader) using direct `kill(2)` or `Sudo`.
pub(crate) async fn signal_with_authority(
    identity: ProcessIdentity,
    signal: i32,
    authority: &SignalAuthority,
) -> Result<(), RuntimeError> {
    match authority {
        SignalAuthority::Direct => signal_process_group(identity, signal),
        SignalAuthority::Sudo {
            target_user,
            authority: sudo_auth,
        } => {
            signal_sudo_with(
                identity,
                || process_is_root_owned(identity),
                || {
                    list_live_pgid_members(identity.pgid, identity.start_time_ns)
                        .map_or(true, |m| m.into_iter().any(|p| p.pid != identity.pid))
                },
                |t| run_sudo_signal(target_user, sudo_auth, signal, t, identity),
            )
            .await
        }
    }
}

async fn signal_sudo_with<Fut: std::future::Future<Output = Result<(), RuntimeError>>>(
    identity: ProcessIdentity,
    is_root_leader: impl FnOnce() -> bool,
    has_non_leader_pgid_members: impl FnOnce() -> bool,
    mut runner: impl FnMut(SignalTarget) -> Fut,
) -> Result<(), RuntimeError> {
    verify_process_identity(identity)?;
    if identity.pgid > 1 && identity.pgid != own_pgid() && i32::try_from(identity.pgid).is_ok() {
        match runner(SignalTarget::ProcessGroup(identity.pgid)).await {
            Ok(()) => return Ok(()),
            Err(err @ RuntimeError::ProcessNotFound { .. }) => {
                if is_root_leader() {
                    return (!has_non_leader_pgid_members()).then_some(()).ok_or(err);
                }
            }
            Err(err) => {
                let drained = matches!(
                    &err,
                    RuntimeError::SignalFailed { source, .. }
                        if source.kind() == io::ErrorKind::PermissionDenied
                            && !is_sudo_stderr_error(&source.to_string())
                ) && is_root_leader()
                    && !has_non_leader_pgid_members();
                return drained.then_some(()).ok_or(err);
            }
        }
    }
    verify_process_identity(identity)?;
    runner(SignalTarget::Process(identity.pid)).await
}

/// Signals a verified process-group survivor (by `-pgid` when safe, plus individual `pid`)
/// using `authority`.
pub(crate) async fn signal_verified_survivor(
    survivor: ProcessIdentity,
    signal: i32,
    authority: &SignalAuthority,
) -> Result<(), RuntimeError> {
    match authority {
        SignalAuthority::Direct => signal_direct_pid_only(survivor, signal),
        SignalAuthority::Sudo {
            target_user,
            authority: sudo_auth,
        } => {
            verify_process_identity(survivor)?;
            run_sudo_signal(
                target_user,
                sudo_auth,
                signal,
                SignalTarget::Process(survivor.pid),
                survivor,
            )
            .await
        }
    }
}

const SUDO_SIGNAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

async fn run_sudo_signal(
    target_user: &str,
    authority: &SudoSignalAuthority,
    signal: i32,
    target: SignalTarget,
    identity: ProcessIdentity,
) -> Result<(), RuntimeError> {
    let sig_err = |source| RuntimeError::SignalFailed {
        pid: identity.pid,
        pgid: identity.pgid,
        signal,
        source,
    };
    let (sudo_bin, argv) = build_sudo_signal_argv(target_user, authority, signal, target)?;
    let child = tokio::process::Command::new(&sudo_bin)
        .args(&argv)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(sig_err)?;
    let output = tokio::time::timeout(SUDO_SIGNAL_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| {
            sig_err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "sudo signal timed out after {}s",
                    SUDO_SIGNAL_TIMEOUT.as_secs()
                ),
            ))
        })?
        .map_err(sig_err)?;
    if output.status.success() {
        return Ok(());
    }
    if let Err(err @ (RuntimeError::ProcessNotFound { .. } | RuntimeError::PidReused { .. })) =
        verify_process_identity(identity)
    {
        return Err(err);
    }
    let stderr_msg = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    if !is_sudo_stderr_error(&stderr_msg)
        && stderr_msg.to_ascii_lowercase().contains("no such process")
    {
        return Err(RuntimeError::ProcessNotFound { pid: identity.pid });
    }
    Err(sig_err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        if stderr_msg.is_empty() {
            format!("sudo signal exited with status {}", output.status)
        } else {
            stderr_msg
        },
    )))
}

/// Builds the exact clean environment map passed to a spawned lane.
///
/// Runtime-owned variables (`FOREMAN_PORT_BASE`, `FOREMAN_PORT_COUNT`, and
/// `FOREMAN_LANE_CAP` when present) always override `env_allowlist`. Shell startup variables and
/// the write-fence marker never come from `env_allowlist`.
pub fn build_clean_env(spec: &SpawnSpec, lease: &PortLease) -> BTreeMap<String, String> {
    let mut env = spec.env_allowlist.clone();
    env.remove(FOREMAN_LANE_CAP_ENV);
    apply_lane_shell_env(&mut env, spec.sandbox.is_some());
    for (key, value) in lease.env_pairs() {
        env.insert(key.to_owned(), value);
    }
    if let Some(ref token) = spec.capability_token {
        env.insert(FOREMAN_LANE_CAP_ENV.to_owned(), token.clone());
    }
    if let Some(ref policy) = spec.sandbox {
        let tmpdir = policy
            .resolved_tmpdir()
            .unwrap_or_else(|_| policy.tmpdir.clone())
            .to_string_lossy()
            .into_owned();
        env.insert("TMPDIR".to_owned(), tmpdir.clone());
        env.insert(CLAUDE_CODE_TMPDIR_ENV.to_owned(), tmpdir);
    }
    env
}

/// Builds the deduplicated group list passed to `setgroups(2)` prior to `setgid`/`setuid`.
///
/// Always includes `primary_gid` first so `ngroups >= 1` (required on Darwin) and all
/// inherited root supplementary groups are cleared.
pub fn build_group_list(primary_gid: u32, supplementary_gids: &[u32]) -> Vec<libc::gid_t> {
    let primary = primary_gid as libc::gid_t;
    let mut groups = Vec::with_capacity(supplementary_gids.len().saturating_add(1));
    groups.push(primary);
    for &gid in supplementary_gids {
        let raw = gid as libc::gid_t;
        if !groups.contains(&raw) {
            groups.push(raw);
        }
    }
    groups
}

/// Builds the one-time non-interactive `sudo` command and argv for [`PrivilegeStrategy::SudoOnce`].
///
/// Passes `-H` (`--set-home`) so macOS `sudo` sets `HOME` to `target_user`'s authoritative
/// passwd home directory rather than inheriting the founder's private `0700` `HOME`.
pub fn build_sudo_once_argv(
    target_user: &str,
    wrapper_path: Option<&Path>,
    program: &Path,
    args: &[String],
    env_keys: &[String],
) -> (PathBuf, Vec<OsString>) {
    let mut argv: Vec<OsString> = Vec::with_capacity(args.len() + 8);
    argv.push(OsString::from("-n"));
    argv.push(OsString::from("-H"));
    argv.push(OsString::from("-u"));
    argv.push(OsString::from(target_user));
    let filtered_keys: Vec<&str> = env_keys
        .iter()
        .map(String::as_str)
        .filter(|k| !k.eq_ignore_ascii_case("HOME"))
        .collect();
    if !filtered_keys.is_empty() {
        argv.push(OsString::from(format!(
            "--preserve-env={}",
            filtered_keys.join(",")
        )));
    }
    argv.push(OsString::from("--"));
    if let Some(wrapper) = wrapper_path {
        argv.push(wrapper.as_os_str().to_os_string());
    }
    argv.push(program.as_os_str().to_os_string());
    for arg in args {
        argv.push(OsString::from(arg));
    }
    (PathBuf::from(SUDO_BIN_PATH), argv)
}

/// Builds a configured `std::process::Command` with clean environment, piped stdout/stderr,
/// working directory, session/process-group isolation, and optional `pre_exec` privilege drop.
pub(crate) fn build_std_command(
    spec: &SpawnSpec,
    lease: &PortLease,
) -> Result<Command, RuntimeError> {
    let mut env = build_clean_env(spec, lease);

    let (effective_program, effective_args) = sandbox_command(spec)?;

    let mut drop_spec = None;

    let mut cmd = match &spec.privilege {
        PrivilegeStrategy::CurrentUser => {
            let mut c = Command::new(&effective_program);
            c.args(&effective_args);
            c
        }
        PrivilegeStrategy::DropUidGid {
            uid,
            gid,
            supplementary_gids,
        } => {
            let groups = build_group_list(*gid, supplementary_gids);
            drop_spec = Some((*uid as libc::uid_t, *gid as libc::gid_t, groups));
            let mut c = Command::new(&effective_program);
            c.args(&effective_args);
            c
        }
        PrivilegeStrategy::SudoOnce {
            target_user,
            wrapper_path,
            ..
        } => sudo_workspace_command(
            target_user,
            wrapper_path.as_deref(),
            &spec.workspace_path,
            (effective_program, effective_args),
            &mut env,
        )?,
    };

    let cwd = match spec.privilege {
        PrivilegeStrategy::SudoOnce { .. } => Path::new("/"),
        _ => &spec.workspace_path,
    };
    cmd.current_dir(cwd)
        .stdin(if spec.stdin_bytes.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear()
        .envs(&env);

    configure_lane_child(&mut cmd, drop_spec);

    Ok(cmd)
}

type UidDrop = (libc::uid_t, libc::gid_t, Vec<libc::gid_t>);

/// Marks every descriptor above stderr close-on-exec, so the lane keeps only its standard streams.
///
/// macOS sets `FD_CLOEXEC` in a second system call after `pipe(2)`, `socket(2)` and `accept(2)`,
/// so a descriptor that another thread is creating reaches a forked child without the flag. A
/// lane that kept one would hold another child's pipe or a daemon socket open while it runs.
#[cfg(target_os = "macos")]
fn close_inherited_descriptors_on_exec() -> io::Result<()> {
    // SAFETY: Both calls are system calls that touch no memory of this process. Without a buffer,
    // PROC_PIDLISTFDS reports the size of the descriptor table, which bounds every open descriptor.
    unsafe {
        let listed = libc::proc_pidinfo(
            libc::getpid(),
            libc::PROC_PIDLISTFDS,
            0,
            std::ptr::null_mut(),
            0,
        );
        if listed <= 0 {
            return Err(io::Error::last_os_error());
        }
        let table_len = listed / size_of::<libc::proc_fdinfo>() as libc::c_int;
        for fd in (libc::STDERR_FILENO + 1)..table_len {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            if flags >= 0
                && flags & libc::FD_CLOEXEC == 0
                && libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) == -1
            {
                return Err(io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

fn configure_lane_child(cmd: &mut Command, drop_spec: Option<UidDrop>) {
    // SAFETY: The closure runs between fork() and exec() and performs only
    // async-signal-safe syscalls on pre-allocated data (no heap allocations or locks).
    unsafe {
        cmd.pre_exec(move || {
            #[cfg(target_os = "macos")]
            close_inherited_descriptors_on_exec()?;

            if libc::setsid() == -1 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EPERM) || libc::setpgid(0, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
            }

            if let Some((uid, gid, ref groups)) = drop_spec {
                set_supplementary_groups(groups)?;
                if libc::setgid(gid) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::setuid(uid) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::getuid() != uid
                    || libc::geteuid() != uid
                    || libc::getgid() != gid
                    || libc::getegid() != gid
                {
                    return Err(io::Error::from_raw_os_error(libc::EPERM));
                }
            }

            libc::umask(0o022);
            Ok(())
        });
    }
}

fn sandbox_command(spec: &SpawnSpec) -> Result<(PathBuf, Vec<String>), RuntimeError> {
    let command = if let Some(ref policy) = spec.sandbox {
        #[cfg(target_os = "macos")]
        {
            let profile = render_seatbelt_profile(policy)?;
            let program_str = spec
                .program
                .to_str()
                .ok_or_else(|| RuntimeError::InvalidConfig {
                    reason: "spawn program path must be valid UTF-8 when sandbox is enabled"
                        .to_owned(),
                })?;
            if program_str.is_empty() || program_str.contains('\0') {
                return Err(RuntimeError::InvalidConfig {
                    reason: "spawn program path must be non-empty and free of NUL bytes".to_owned(),
                });
            }
            let mut args = vec![
                "-p".to_owned(),
                profile,
                "--".to_owned(),
                program_str.to_owned(),
            ];
            args.extend(spec.args.iter().cloned());
            (PathBuf::from(SANDBOX_EXEC_BIN_PATH), args)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = policy;
            return Err(RuntimeError::InvalidConfig {
                reason: "macOS Seatbelt write-fence (SandboxPolicy) is only supported on macOS"
                    .to_owned(),
            });
        }
    } else {
        (spec.program.clone(), spec.args.clone())
    };
    Ok(command)
}

fn sudo_workspace_command(
    target_user: &str,
    wrapper_path: Option<&Path>,
    workspace_path: &Path,
    command: (PathBuf, Vec<String>),
    env: &mut BTreeMap<String, String>,
) -> Result<Command, RuntimeError> {
    let (program, program_args) = command;
    // Only the lane user can traverse its workspace. BSD env consumes -C
    // before assignments and treats "--" after an assignment as a utility.
    let workspace = workspace_path
        .to_str()
        .filter(|s| {
            workspace_path.is_absolute()
                && !s.contains('\0')
                && !workspace_path.iter().any(|part| part == "..")
        })
        .ok_or_else(|| RuntimeError::InvalidConfig {
            reason: "SudoOnce requires an absolute UTF-8 workspace without NUL or '..'".into(),
        })?;
    let utility = program
        .to_str()
        .filter(|s| !s.is_empty() && !s.starts_with('-') && !s.contains(['\0', '=']))
        .ok_or_else(|| RuntimeError::InvalidConfig {
            reason: "unsafe spawn program for /usr/bin/env".into(),
        })?;
    let mut args = vec!["-C".to_owned(), workspace.to_owned()];
    // sudo can replace PATH via secure_path and scrubs TMPDIR even under SETENV.
    for key in ["TMPDIR", CLAUDE_CODE_TMPDIR_ENV, "PATH"] {
        let Some(value) = env.remove(key) else {
            continue;
        };
        if value.contains('\0') || (key == "TMPDIR" && value.is_empty()) {
            return Err(RuntimeError::InvalidConfig {
                reason: format!("invalid {key} value"),
            });
        }
        args.push(format!("{key}={value}"));
    }
    args.push(utility.to_owned());
    args.extend(program_args);
    // Strip any caller-supplied `HOME` before building `--preserve-env=` and `cmd.envs`
    // so `sudo --preserve-env=HOME` (under `SETENV:`) can never override `-H` (`reset_home`).
    env.retain(|k, _| !k.eq_ignore_ascii_case("HOME"));
    let env_keys: Vec<String> = env.keys().cloned().collect();
    let (sudo_bin, argv) = build_sudo_once_argv(
        target_user,
        wrapper_path,
        Path::new(ENV_BIN_PATH),
        &args,
        &env_keys,
    );
    let mut c = Command::new(sudo_bin);
    c.args(argv);
    Ok(c)
}

fn set_supplementary_groups(groups: &[libc::gid_t]) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    let count = libc::c_int::try_from(groups.len()).map_err(|_| Errno::EINVAL)?;
    #[cfg(not(target_os = "macos"))]
    let count = groups.len();
    let dummy: libc::gid_t = 0;
    let ptr = if groups.is_empty() {
        &dummy
    } else {
        groups.as_ptr()
    };
    // SAFETY: `ptr` points to `count` initialized group IDs, or to `dummy` when count is zero.
    Errno::result(unsafe { libc::setgroups(count, ptr) })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::{
        FOREMAN_PORT_BASE_ENV, FOREMAN_PORT_COUNT_ENV, PortAllocator, PortPoolConfig,
    };
    use crate::streams::OutputLimits;
    use foreman_protocol::LaneAccount;
    use uuid::Uuid;

    #[test]
    fn process_group_with_only_terminated_members_is_idle() {
        let leader = ProcInfo {
            pid: 42,
            pgid: 42,
            start_time_ns: 1,
            is_terminated: true,
        };
        let zombie = ProcInfo {
            pid: 43,
            start_time_ns: 2,
            ..leader
        };
        assert!(process_group_members_are_idle(42, &[leader, zombie]));
        let live = ProcInfo {
            is_terminated: false,
            ..zombie
        };
        assert!(!process_group_members_are_idle(42, &[leader, live]));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_group_denial_means_exited_only_when_no_live_member_remains() {
        use std::os::unix::process::CommandExt as _;

        let mut child = Command::new("/bin/cat")
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        let identity = ProcessIdentity {
            pid,
            pgid: pid,
            start_time_ns: process_start_time_ns(pid).unwrap(),
        };
        assert!(!is_exited_group_denial(Errno::EPERM, pid));
        signal_verified_group(identity, 0).unwrap();

        let group = Pid::from_raw(pid as i32);
        let assert_exited = || {
            assert_eq!(killpg(group, None), Err(Errno::EPERM));
            assert!(matches!(
                signal_verified_group(identity, libc::SIGKILL),
                Err(RuntimeError::ProcessNotFound { pid: gone }) if gone == pid
            ));
        };
        drop(child.stdin.take());
        while killpg(group, None).is_ok() {}
        assert_exited();
        while !child_exited_unreaped(group).unwrap() {
            std::thread::yield_now();
        }
        assert_exited();
        assert!(!is_exited_group_denial(Errno::EINVAL, pid));
        for invalid in [0, 1, u32::MAX] {
            assert!(!is_exited_group_denial(Errno::EPERM, invalid));
        }
        child.wait().unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_group_scan_shows_exit_only_when_it_succeeds_and_every_member_is_exiting() {
        use darwin_proc::{DARWIN_P_WEXIT, DARWIN_SZOMB, KinfoProcRaw};

        const DARWIN_SRUN: libc::c_char = 2;
        let member = |p_stat, p_flag| {
            let mut entry = KinfoProcRaw::zeroed();
            entry.p_stat = p_stat;
            entry.p_flag = p_flag;
            entry
        };
        let live = member(DARWIN_SRUN, 0);
        let zombie = member(DARWIN_SZOMB, 0);
        let exiting = member(DARWIN_SRUN, DARWIN_P_WEXIT);
        for (case, scan, exited) in [
            ("live", Ok(vec![live]), false),
            ("zombie", Ok(vec![zombie]), true),
            ("exiting", Ok(vec![exiting]), true),
            ("zombie and exiting", Ok(vec![zombie, exiting]), true),
            ("live among exited", Ok(vec![zombie, exiting, live]), false),
            ("no members", Ok(Vec::new()), true),
            (
                "scan failure",
                Err(RuntimeError::Io(Errno::ENOMEM.into())),
                false,
            ),
        ] {
            assert_eq!(scan_shows_group_exited(scan), exited, "{case}");
        }
    }

    #[test]
    fn parse_linux_proc_stat_parses_state_pgrp_starttime_and_tricky_comm() {
        let running = "4321 (my (weird) proc) R 1 4320 4320 0 -1 4194304 10 0 0 0 1 2 0 0 20 0 1 0 987654 12345 100";
        let parsed = parse_linux_proc_stat(running).unwrap();
        assert_eq!(parsed.state, 'R');
        assert_eq!(parsed.pgrp, 4320);
        assert_eq!(parsed.starttime_ticks, 987_654);
        assert!(!parsed.is_terminated_state());
        assert_eq!(
            parse_linux_proc_stat_starttime_ticks(running),
            Some(987_654)
        );

        for (line, expected_state, expected_terminated) in [
            (
                "100 (worker) S 1 100 100 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 555 0 0",
                'S',
                false,
            ),
            (
                "100 (worker) Z 1 100 100 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 555 0 0",
                'Z',
                true,
            ),
            (
                "100 (worker) X 1 100 100 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 555 0 0",
                'X',
                true,
            ),
            (
                "100 (worker) x 1 100 100 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 555 0 0",
                'x',
                true,
            ),
        ] {
            let stat = parse_linux_proc_stat(line).unwrap();
            assert_eq!(stat.state, expected_state);
            assert_eq!(stat.is_terminated_state(), expected_terminated);
            assert_eq!(stat.starttime_ticks, 555);
        }

        assert_eq!(parse_linux_proc_stat("malformed"), None);
        assert_eq!(parse_linux_proc_stat("100 (ok) TOO_LONG 1 2 3"), None);
    }

    #[test]
    fn decode_wait_status_handles_exit_and_signal() {
        assert_eq!(decode_wait_status(0), LaneExitOutcome::Exited { code: 0 });
        assert_eq!(
            decode_wait_status(42 << 8),
            LaneExitOutcome::Exited { code: 42 }
        );
        assert_eq!(
            decode_wait_status(libc::SIGTERM),
            LaneExitOutcome::Signaled {
                signal: libc::SIGTERM
            }
        );
        assert_eq!(
            decode_wait_status(libc::SIGKILL),
            LaneExitOutcome::Signaled {
                signal: libc::SIGKILL
            }
        );
    }

    #[test]
    fn build_group_list_places_primary_first_and_deduplicates() {
        assert_eq!(build_group_list(20, &[]), vec![20]);
        assert_eq!(build_group_list(20, &[80, 20, 100, 80]), vec![20, 80, 100]);
    }

    #[test]
    fn build_clean_env_injects_ports_and_capability_and_prevents_spoofing() {
        let allocator = PortAllocator::new(PortPoolConfig {
            base_port: 54_000,
            stride: 50,
            max_slots: 4,
        })
        .unwrap();
        let lease = allocator.allocate().unwrap();

        let mut spec = SpawnSpec {
            attempt_id: Uuid::new_v4(),
            repo: "org/repo".to_owned(),
            issue: 7,
            account: LaneAccount::Routed,
            program: PathBuf::from("/bin/true"),
            args: vec![],
            workspace_path: PathBuf::from("/tmp"),
            capability_token: None,
            env_allowlist: BTreeMap::from([
                ("CUSTOM".to_owned(), "ok".to_owned()),
                (FOREMAN_LANE_CAP_ENV.to_owned(), "spoofed".to_owned()),
                (FOREMAN_PORT_BASE_ENV.to_owned(), "1".to_owned()),
            ]),
            privilege: PrivilegeStrategy::CurrentUser,
            output_limits: OutputLimits::default(),
            sandbox: None,
            stdin_bytes: None,
        };

        let env_without_cap = build_clean_env(&spec, &lease);
        assert_eq!(
            env_without_cap.get("CUSTOM").map(String::as_str),
            Some("ok")
        );
        assert_eq!(
            env_without_cap
                .get(FOREMAN_PORT_BASE_ENV)
                .map(String::as_str),
            Some("54000")
        );
        assert_eq!(
            env_without_cap
                .get(FOREMAN_PORT_COUNT_ENV)
                .map(String::as_str),
            Some("50")
        );
        assert!(!env_without_cap.contains_key(FOREMAN_LANE_CAP_ENV));

        spec.capability_token = Some("v1.real.sig".to_owned());
        let env_with_cap = build_clean_env(&spec, &lease);
        assert_eq!(
            env_with_cap.get(FOREMAN_LANE_CAP_ENV).map(String::as_str),
            Some("v1.real.sig")
        );

        let tmp = tempfile::tempdir().unwrap();
        let alias = tmp.path().join("tmpdir-alias");
        std::os::unix::fs::symlink(tmp.path(), &alias).unwrap();
        spec.sandbox = Some(crate::seatbelt::SandboxPolicy::new(
            &spec.workspace_path,
            alias,
        ));
        spec.env_allowlist
            .insert("CLAUDE_CODE_TMPDIR".to_owned(), "/tmp/spoofed".to_owned());
        let sandbox_env = build_clean_env(&spec, &lease);
        assert_eq!(
            sandbox_env["TMPDIR"],
            tmp.path().canonicalize().unwrap().display().to_string()
        );
        assert_eq!(sandbox_env["CLAUDE_CODE_TMPDIR"], sandbox_env["TMPDIR"]);

        for key in [
            "BASH_ENV",
            "ENV",
            "PROMPT_COMMAND",
            "ZDOTDIR",
            "zdotdir",
            "FOREMAN_SEATBELT_ACTIVE",
        ] {
            spec.env_allowlist
                .insert(key.to_owned(), "/spoofed".to_owned());
        }
        for fenced in [true, false] {
            if !fenced {
                spec.sandbox = None;
            }
            let env = build_clean_env(&spec, &lease);
            assert!(!env.values().any(|value| value == "/spoofed"), "{env:?}");
            assert_eq!(env["ZDOTDIR"], crate::seatbelt::LANE_ZDOTDIR);
            assert_eq!(env["LC_ALL"], crate::seatbelt::LANE_DEFAULT_LC_ALL);
            let marker = env.get("FOREMAN_SEATBELT_ACTIVE").map(String::as_str);
            assert_eq!(marker, fenced.then_some("1"));
        }
    }

    #[test]
    fn build_sudo_once_argv_is_non_interactive_and_supports_wrapper() {
        let (bin, argv) = build_sudo_once_argv(
            "foreman-lane",
            Some(Path::new("/usr/local/libexec/wrap")),
            Path::new("/usr/bin/env"),
            &["--version".to_owned()],
            &[
                "FOREMAN_PORT_BASE".to_owned(),
                "HOME".to_owned(),
                "home".to_owned(),
                "PATH".to_owned(),
            ],
        );
        assert_eq!(bin, PathBuf::from(SUDO_BIN_PATH));
        let rendered: Vec<String> = argv
            .into_iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            rendered,
            vec![
                "-n",
                "-H",
                "-u",
                "foreman-lane",
                "--preserve-env=FOREMAN_PORT_BASE,PATH",
                "--",
                "/usr/local/libexec/wrap",
                "/usr/bin/env",
                "--version",
            ]
        );
    }

    #[test]
    fn build_sudo_signal_argv_validates_inputs_and_formats_term_kill_targets() {
        let kill_auth = SudoSignalAuthority::default();
        let (bin, term_pgid) = build_sudo_signal_argv(
            "foreman-lane",
            &kill_auth,
            libc::SIGTERM,
            SignalTarget::ProcessGroup(4242),
        )
        .unwrap();
        assert_eq!(bin, PathBuf::from(SUDO_BIN_PATH));
        let rendered: Vec<String> = term_pgid
            .into_iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            rendered,
            vec![
                "-n",
                "-u",
                "foreman-lane",
                "--",
                "/usr/bin/env",
                "--",
                "/bin/kill",
                "-TERM",
                "--",
                "-4242",
            ]
        );

        let helper_auth = SudoSignalAuthority::SignalHelper {
            helper_path: PathBuf::from("/usr/local/libexec/foreman-lane-kill"),
        };
        let (_, kill_pid) = build_sudo_signal_argv(
            "foreman-lane",
            &helper_auth,
            libc::SIGKILL,
            SignalTarget::Process(9001),
        )
        .unwrap();
        let rendered_helper: Vec<String> = kill_pid
            .into_iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            rendered_helper,
            vec![
                "-n",
                "-u",
                "foreman-lane",
                "--",
                "/usr/bin/env",
                "--",
                "/usr/local/libexec/foreman-lane-kill",
                "-KILL",
                "--",
                "9001",
            ]
        );

        assert!(matches!(
            build_sudo_signal_argv(
                "root",
                &kill_auth,
                libc::SIGTERM,
                SignalTarget::ProcessGroup(4242),
            ),
            Err(RuntimeError::PrivilegeDropFailed { .. })
        ));
        assert!(matches!(
            build_sudo_signal_argv(
                "foreman-lane",
                &SudoSignalAuthority::SudoKill {
                    kill_path: PathBuf::from("relative/kill"),
                },
                libc::SIGTERM,
                SignalTarget::ProcessGroup(4242),
            ),
            Err(RuntimeError::InvalidConfig { .. })
        ));
        for bad in [
            SudoSignalAuthority::SudoKill {
                kill_path: "/tmp/a=b".into(),
            },
            SudoSignalAuthority::SignalHelper {
                helper_path: "/bin/kill\0x".into(),
            },
        ] {
            let tg = SignalTarget::ProcessGroup(4242);
            let r = build_sudo_signal_argv("foreman-lane", &bad, libc::SIGTERM, tg);
            assert!(matches!(r, Err(RuntimeError::InvalidConfig { .. })));
        }
        assert!(matches!(
            build_sudo_signal_argv(
                "foreman-lane",
                &kill_auth,
                libc::SIGTERM,
                SignalTarget::ProcessGroup(1),
            ),
            Err(RuntimeError::InvalidConfig { .. })
        ));
        assert!(matches!(
            build_sudo_signal_argv("foreman-lane", &kill_auth, 999, SignalTarget::Process(4242),),
            Err(RuntimeError::InvalidConfig { .. })
        ));

        let status = Command::new("/bin/sh")
            .args(["-c", r#"/usr/bin/env -- /bin/kill -0 -- "$$""#])
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[tokio::test]
    async fn signal_sudo_with_propagates_errors_and_handles_root_sudo_pgid_drain() {
        use SignalTarget::{Process, ProcessGroup};
        use io::ErrorKind::{PermissionDenied as D, TimedOut as T};
        assert!(is_sudo_stderr_error("warn\n  sudo: a password is required"));
        assert!(!is_sudo_stderr_error("kill: -42: Operation not permitted"));
        let (pid, pgid) = (std::process::id(), own_pgid().wrapping_add(1).max(2));
        let id = ProcessIdentity {
            pid,
            pgid,
            start_time_ns: process_live_start_time_ns(pid).unwrap(),
        };
        let cases = [
            (true, false, Some((D, "sudo: no")), false, false),
            (true, true, Some((D, "kill: EPERM")), false, false),
            (false, false, Some((D, "kill: EPERM")), false, false),
            (false, false, Some((T, "timed out")), false, false),
            (true, false, Some((D, "kill: EPERM")), true, false),
            (true, false, None, true, false),
            (false, false, None, true, true),
        ];
        for (root, members, spec, ok, fb) in cases {
            let mut seen = Vec::new();
            let mut err = Some(match spec {
                Some((k, m)) => RuntimeError::SignalFailed {
                    pid,
                    pgid,
                    signal: libc::SIGTERM,
                    source: io::Error::new(k, m),
                },
                None => RuntimeError::ProcessNotFound { pid },
            });
            let run = |t| {
                seen.push(t);
                std::future::ready(match t {
                    ProcessGroup(_) => Err(err.take().unwrap()),
                    Process(_) => Ok(()),
                })
            };
            let got = signal_sudo_with(id, || root, || members, run).await;
            assert_eq!((got.is_ok(), seen.len()), (ok, 1 + usize::from(fb)));
            assert_eq!(seen[0], ProcessGroup(pgid));
            assert!(!fb || seen[1] == Process(pid));
        }
    }

    #[test]
    fn lane_child_uses_standard_umask() {
        const ISOLATED: &str = "FOREMAN_TEST_LANE_CHILD_UMASK";
        if std::env::var_os(ISOLATED).is_none() {
            let output = Command::new("/bin/sh")
                .args(["-c", r#"umask 077 && exec "$@""#, "--"])
                .arg(std::env::current_exe().unwrap())
                .args(["--exact", "process::tests::lane_child_uses_standard_umask"])
                .env(ISOLATED, "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{stdout}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "umask"]);
        configure_lane_child(&mut cmd, None);
        let output = cmd.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let mask = String::from_utf8(output.stdout).unwrap();
        assert_eq!(u32::from_str_radix(mask.trim(), 8), Ok(0o022));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn lane_child_inherits_no_descriptor_above_stderr() {
        use std::os::fd::AsRawFd as _;

        let held = std::fs::File::open("/dev/null").unwrap();
        let inherited = held.as_raw_fd();
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", r#"[ ! -e "/dev/fd/$1" ]"#, "--"])
            .arg(inherited.to_string());
        // SAFETY: fcntl is async-signal-safe. It clears FD_CLOEXEC in the child only, as on a
        // descriptor that another thread was still creating when the child forked.
        unsafe {
            cmd.pre_exec(move || match libc::fcntl(inherited, libc::F_SETFD, 0) {
                -1 => Err(io::Error::last_os_error()),
                _ => Ok(()),
            });
        }
        configure_lane_child(&mut cmd, None);
        assert!(cmd.status().unwrap().success());
    }

    fn build_with_private_workspace(
        spec: &SpawnSpec,
        lease: &PortLease,
    ) -> Result<Command, RuntimeError> {
        use std::os::unix::fs::PermissionsExt;
        let ws = &spec.workspace_path;
        std::fs::set_permissions(ws, std::fs::Permissions::from_mode(0o000)).unwrap();
        let result = build_std_command(spec, lease);
        std::fs::set_permissions(ws, std::fs::Permissions::from_mode(0o700)).unwrap();
        result
    }

    fn sudo_once_sandbox_fixture() -> (
        tempfile::TempDir,
        PathBuf,
        PathBuf,
        PortAllocator,
        PortLease,
        SpawnSpec,
    ) {
        use crate::seatbelt::SandboxPolicy;

        let lane_path = "/Users/lane user/.local/bin:/usr/bin:/bin";
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("issue-1");
        let lane_tmp = tmp.path().join(".tmp-1");
        std::fs::create_dir(&ws).unwrap();
        std::fs::create_dir_all(&lane_tmp).unwrap();

        let allocator = PortAllocator::new(PortPoolConfig {
            base_port: 54_200,
            stride: 10,
            max_slots: 2,
        })
        .unwrap();
        let lease = allocator.allocate().unwrap();

        let spec = SpawnSpec {
            attempt_id: Uuid::new_v4(),
            repo: "vulcancodehq/foreman".to_owned(),
            issue: 42,
            account: LaneAccount::Primary,
            program: PathBuf::from("/bin/sh"),
            args: vec![
                "-c".to_owned(),
                r#"test "$PATH" = "$2" && /bin/mkdir "${CLAUDE_CODE_TMPDIR:-$1}/claude-tool""#
                    .to_owned(),
                "_".to_owned(),
                tmp.path().display().to_string(),
                lane_path.to_owned(),
            ],
            workspace_path: ws.clone(),
            capability_token: None,
            env_allowlist: BTreeMap::from([
                ("HOME".to_owned(), "/Users/spoof-founder".to_owned()),
                ("PATH".to_owned(), lane_path.to_owned()),
                ("TMPDIR".to_owned(), "/tmp/spoofed".to_owned()),
            ]),
            privilege: PrivilegeStrategy::SudoOnce {
                target_user: "foreman-lane".to_owned(),
                wrapper_path: None,
                signal_authority: SudoSignalAuthority::default(),
            },
            output_limits: OutputLimits::default(),
            sandbox: Some(SandboxPolicy::new(&ws, &lane_tmp)),
            stdin_bytes: None,
        };

        (tmp, ws, lane_tmp, allocator, lease, spec)
    }

    #[test]
    fn build_std_command_orders_sandbox_exec_strictly_after_sudo_once_and_sets_tmpdir() {
        let fixture = sudo_once_sandbox_fixture();
        let (.., lease, spec) = &fixture;
        let res = build_with_private_workspace(spec, lease);
        #[cfg(target_os = "macos")]
        {
            let (_, ws, lane_tmp, ..) = &fixture;
            let canon_tmp = std::fs::canonicalize(lane_tmp).unwrap();
            let lane_path = &spec.env_allowlist["PATH"];
            let cmd = res.expect("macOS SudoOnce + SandboxPolicy builds cleanly");
            assert_eq!(cmd.get_program(), std::ffi::OsStr::new(SUDO_BIN_PATH));
            let argv: Vec<String> = cmd
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            assert_eq!(cmd.get_current_dir(), Some(Path::new("/")));
            let dd_pos = argv
                .iter()
                .position(|a| a == "--")
                .expect("sudo -- separator present");
            let env_pos = argv
                .iter()
                .position(|a| a == ENV_BIN_PATH)
                .expect("/usr/bin/env present in argv");
            let sandbox_pos = argv
                .iter()
                .position(|a| a == SANDBOX_EXEC_BIN_PATH)
                .expect("sandbox-exec present in argv");
            assert_eq!(
                env_pos,
                dd_pos + 1,
                "/usr/bin/env must immediately follow `sudo -n -H -u <user> --`: argv={argv:?}"
            );
            assert_eq!(sandbox_pos, env_pos + 6);
            assert_eq!(argv[0], "-n");
            assert_eq!(argv[1], "-H");
            assert_eq!(argv[2], "-u");
            assert_eq!(argv[3], "foreman-lane");
            assert!(
                argv[4].starts_with("--preserve-env=")
                    && !argv[4].contains("TMPDIR")
                    && !argv[4].contains("HOME"),
                "sudo --preserve-env must NOT pass TMPDIR or HOME: argv={argv:?}"
            );
            assert!(
                !cmd.get_envs()
                    .any(|(k, _)| k.to_string_lossy().eq_ignore_ascii_case("HOME")),
                "SudoOnce child env must strip HOME so --preserve-env cannot defeat -H"
            );
            assert_eq!(argv[env_pos + 1], "-C");
            assert_eq!(Path::new(&argv[env_pos + 2]), ws.as_path());
            assert_eq!(argv[env_pos + 3], format!("TMPDIR={}", canon_tmp.display()));
            assert_eq!(
                argv[env_pos + 4],
                format!("CLAUDE_CODE_TMPDIR={}", canon_tmp.display())
            );
            assert_eq!(argv[env_pos + 5], format!("PATH={lane_path}"));
            assert_eq!(argv[sandbox_pos + 1], "-p");
            assert!(argv[sandbox_pos + 2].contains("(deny file-write* (subpath \"/\"))"));
            assert!(argv[sandbox_pos + 2].contains("(deny file-link (subpath \"/\"))"));
            assert!(argv[sandbox_pos + 2].contains("(deny file-clone (subpath \"/\"))"));
            assert_eq!(argv[sandbox_pos + 3], "--");
            assert_eq!(argv[sandbox_pos + 4], "/bin/sh");
            assert_eq!(&argv[sandbox_pos + 5..], spec.args);
        }
        #[cfg(not(target_os = "macos"))]
        {
            assert!(
                matches!(res, Err(RuntimeError::InvalidConfig { .. })),
                "non-macOS must fail closed when SandboxPolicy is requested"
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "requires unsandboxed macOS host (Seatbelt cannot nest)"]
    fn live_sandbox_exec_after_sudo_once_sets_tmpdir_and_path() {
        let (_tmp, _, lane_tmp, _allocator, lease, spec) = sudo_once_sandbox_fixture();
        let canon_tmp = std::fs::canonicalize(lane_tmp).unwrap();
        let cmd = build_with_private_workspace(&spec, &lease)
            .expect("macOS SudoOnce + SandboxPolicy builds cleanly");
        let argv: Vec<_> = cmd.get_args().collect();
        let env_pos = argv
            .iter()
            .position(|&a| a == ENV_BIN_PATH)
            .expect("/usr/bin/env present in argv");
        let out = Command::new(ENV_BIN_PATH)
            .args(&argv[env_pos + 1..])
            .env_clear()
            .current_dir("/")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(canon_tmp.join("claude-tool").is_dir());
    }

    #[test]
    fn build_std_command_defers_chdir_only_for_sudo_and_rejects_ambiguous_operands() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("issue-1");
        let lane_tmp = tmp.path().join(".tmp-1");
        std::fs::create_dir(&ws).unwrap();
        std::fs::create_dir_all(&lane_tmp).unwrap();

        let allocator = PortAllocator::new(PortPoolConfig {
            base_port: 54_220,
            stride: 10,
            max_slots: 2,
        })
        .unwrap();
        let lease = allocator.allocate().unwrap();

        let make_spec = || SpawnSpec {
            attempt_id: Uuid::new_v4(),
            repo: "vulcancodehq/foreman".to_owned(),
            issue: 42,
            account: LaneAccount::Primary,
            program: PathBuf::from("agy"),
            args: vec!["--model".to_owned(), "gemini-4-neon".to_owned()],
            workspace_path: ws.clone(),
            capability_token: None,
            env_allowlist: BTreeMap::from([
                ("HOME".to_owned(), "/Users/spoof-founder".to_owned()),
                (
                    "PATH".to_owned(),
                    "/Users/foreman-lane/.local/bin:/opt/homebrew/bin:/usr/bin:/bin".to_owned(),
                ),
                ("TMPDIR".to_owned(), lane_tmp.display().to_string()),
                (
                    "PAIR_LAUNCHER_FILE".to_owned(),
                    "/tmp/launcher.json".to_owned(),
                ),
            ]),
            privilege: PrivilegeStrategy::SudoOnce {
                target_user: "foreman-lane".to_owned(),
                wrapper_path: None,
                signal_authority: SudoSignalAuthority::default(),
            },
            output_limits: OutputLimits::default(),
            sandbox: None,
            stdin_bytes: None,
        };

        let mut spec = make_spec();
        for privilege in [
            PrivilegeStrategy::CurrentUser,
            PrivilegeStrategy::DropUidGid {
                uid: 42,
                gid: 43,
                supplementary_gids: vec![],
            },
        ] {
            spec.privilege = privilege;
            let cmd = build_with_private_workspace(&spec, &lease).unwrap();
            assert_eq!(cmd.get_current_dir(), Some(ws.as_path()));
        }

        use std::os::unix::ffi::OsStringExt;
        let invalid = PathBuf::from(OsString::from_vec(vec![b'/', 0xff]));
        for with_tmpdir in [false, true] {
            let mut spec = make_spec();
            if !with_tmpdir {
                spec.env_allowlist.remove("TMPDIR");
            }
            let cmd = build_with_private_workspace(&spec, &lease).unwrap();
            assert_eq!(cmd.get_current_dir(), Some(Path::new("/")));
            assert_eq!(cmd.get_program(), SUDO_BIN_PATH);
            let argv: Vec<_> = cmd.get_args().map(|a| a.to_str().unwrap()).collect();
            assert_eq!(argv[..4], ["-n", "-H", "-u", "foreman-lane"]);
            assert!(
                argv[4].starts_with("--preserve-env=")
                    && !argv[4].contains("TMPDIR")
                    && !argv[4].contains("HOME")
                    && !argv[4].contains("PATH")
            );
            assert!(
                !cmd.get_envs()
                    .any(|(k, _)| k.to_string_lossy().eq_ignore_ascii_case("HOME"))
            );
            let mut tail = vec!["--", ENV_BIN_PATH, "-C", ws.to_str().unwrap()];
            let assignment = format!("TMPDIR={}", lane_tmp.display());
            if with_tmpdir {
                tail.push(&assignment);
            }
            tail.extend([
                "PATH=/Users/foreman-lane/.local/bin:/opt/homebrew/bin:/usr/bin:/bin",
                "agy",
                "--model",
                "gemini-4-neon",
            ]);
            assert_eq!(&argv[5..], tail);

            for bad in ["-i", "--", "FOO=bar", "", "a\0b"]
                .map(PathBuf::from)
                .into_iter()
                .chain([invalid.clone()])
            {
                spec.program = bad;
                assert!(matches!(
                    build_std_command(&spec, &lease),
                    Err(RuntimeError::InvalidConfig { .. })
                ));
            }
        }
        let mut spec = make_spec();
        for bad in ["", "-C", "/a\0b", "/a/../b"]
            .map(PathBuf::from)
            .into_iter()
            .chain([invalid])
        {
            spec.workspace_path = bad;
            assert!(matches!(
                build_std_command(&spec, &lease),
                Err(RuntimeError::InvalidConfig { .. })
            ));
        }
    }
}
