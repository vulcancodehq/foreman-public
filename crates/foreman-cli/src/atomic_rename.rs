use std::ffi::{CString, OsStr};
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd};

#[derive(Clone, Copy)]
pub(crate) enum RenameMode {
    Exclusive,
    Exchange,
}

pub(crate) fn rename_at(
    from_dir: BorrowedFd<'_>,
    from: &OsStr,
    to_dir: BorrowedFd<'_>,
    to: &OsStr,
    mode: RenameMode,
) -> io::Result<()> {
    let from = CString::new(from.as_encoded_bytes())?;
    let to = CString::new(to.as_encoded_bytes())?;
    #[cfg(target_os = "macos")]
    let rc = unsafe {
        // SAFETY: Both borrowed directory descriptors remain open and valid throughout the call.
        // The CStrings keep both NUL-terminated names live until renameatx_np returns.
        libc::renameatx_np(
            from_dir.as_raw_fd(),
            from.as_ptr(),
            to_dir.as_raw_fd(),
            to.as_ptr(),
            match mode {
                RenameMode::Exclusive => libc::RENAME_EXCL,
                RenameMode::Exchange => libc::RENAME_SWAP,
            },
        )
    };
    #[cfg(target_os = "linux")]
    let rc = unsafe {
        // SAFETY: Both borrowed directory descriptors remain open and valid throughout the call.
        // The CStrings keep both NUL-terminated names live until renameat2 returns.
        libc::renameat2(
            from_dir.as_raw_fd(),
            from.as_ptr(),
            to_dir.as_raw_fd(),
            to.as_ptr(),
            match mode {
                RenameMode::Exclusive => libc::RENAME_NOREPLACE,
                RenameMode::Exchange => libc::RENAME_EXCHANGE,
            },
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}
