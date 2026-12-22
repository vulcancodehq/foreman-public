//! Linux/POSIX kernel process supervision (`pidfd_open` + `waitid(WNOWAIT)`).

#[cfg(not(target_os = "macos"))]
pub mod wait;
