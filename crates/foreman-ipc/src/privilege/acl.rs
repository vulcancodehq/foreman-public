#[cfg(target_os = "macos")]
pub use macos::has_extended_acl;
#[cfg(target_os = "macos")]
pub(super) use macos::{ExpectedAcl, grants_write};
#[cfg(not(target_os = "macos"))]
pub use mode_only::has_extended_acl;
#[cfg(not(target_os = "macos"))]
pub(super) use mode_only::{ExpectedAcl, grants_write};

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::{CStr, CString, c_char, c_int, c_void};
    use std::fmt::Write as _;
    use std::io;
    use std::os::fd::{AsFd, AsRawFd};
    use std::ptr::{NonNull, null_mut};

    use nix::errno::Errno;
    use uuid::Uuid;

    const ACL_TYPE_EXTENDED: c_int = 0x100;
    const ACL_FIRST_ENTRY: c_int = 0;
    const ACL_NEXT_ENTRY: c_int = -1;
    const ACL_EXTENDED_DENY: c_int = 2;
    const ACL_READ_DATA: u64 = 1 << 1;
    const ACL_EXECUTE: u64 = 1 << 3;
    const ACL_READ_ATTRIBUTES: u64 = 1 << 7;
    const ACL_READ_EXTATTRIBUTES: u64 = 1 << 9;
    const ACL_READ_SECURITY: u64 = 1 << 11;
    const ACL_SYNCHRONIZE: u64 = 1 << 20;
    const READ_ONLY: u64 = ACL_READ_DATA
        | ACL_EXECUTE
        | ACL_READ_ATTRIBUTES
        | ACL_READ_EXTATTRIBUTES
        | ACL_READ_SECURITY
        | ACL_SYNCHRONIZE;

    unsafe extern "C" {
        fn acl_init(count: c_int) -> *mut c_void;
        fn acl_from_text(text: *const c_char) -> *mut c_void;
        fn acl_to_text(acl: *mut c_void, len: *mut libc::ssize_t) -> *mut c_char;
        fn acl_get_fd_np(fd: c_int, kind: c_int) -> *mut c_void;
        fn acl_set_fd(fd: c_int, acl: *mut c_void) -> c_int;
        fn acl_get_entry(acl: *mut c_void, index: c_int, entry: *mut *mut c_void) -> c_int;
        fn acl_get_tag_type(entry: *mut c_void, tag: *mut c_int) -> c_int;
        fn acl_get_permset_mask_np(entry: *mut c_void, mask: *mut u64) -> c_int;
        fn acl_get_qualifier(entry: *mut c_void) -> *mut c_void;
        fn acl_free(value: *mut c_void) -> c_int;
        fn mbr_uid_to_uuid(uid: libc::uid_t, uuid: *mut u8) -> c_int;
    }

    struct Allocation(NonNull<c_void>);

    impl Allocation {
        fn new(value: *mut c_void) -> io::Result<Self> {
            NonNull::new(value)
                .map(Self)
                .ok_or_else(io::Error::last_os_error)
        }

        fn as_ptr(&self) -> *mut c_void {
            self.0.as_ptr()
        }

        fn acl_text(&self) -> io::Result<CString> {
            // SAFETY: self owns a live ACL and a null length pointer is permitted.
            let text = unsafe { acl_to_text(self.as_ptr(), null_mut()) };
            let text = Self::new(text.cast())?;
            // SAFETY: acl_to_text returned a NUL-terminated string that text keeps alive.
            Ok(unsafe { CStr::from_ptr(text.as_ptr().cast()) }.to_owned())
        }
    }

    impl Drop for Allocation {
        fn drop(&mut self) {
            // SAFETY: The pointer is a unique allocation returned by an acl_* call.
            unsafe { acl_free(self.as_ptr()) };
        }
    }

    fn read_acl(file: &impl AsFd) -> io::Result<Option<Allocation>> {
        // SAFETY: file is an open descriptor.
        let acl = unsafe { acl_get_fd_np(file.as_fd().as_raw_fd(), ACL_TYPE_EXTENDED) };
        match Allocation::new(acl) {
            Ok(acl) => Ok(Some(acl)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn user_uuid(uid: u32) -> io::Result<Uuid> {
        let mut uuid = [0; 16];
        // SAFETY: The call writes a 16-byte UUID into the live buffer.
        match unsafe { mbr_uid_to_uuid(uid, uuid.as_mut_ptr()) } {
            0 => Ok(Uuid::from_bytes(uuid)),
            code => Err(io::Error::from_raw_os_error(code)),
        }
    }

    pub fn has_extended_acl(file: &impl AsFd) -> io::Result<bool> {
        Ok(read_acl(file)?.is_some())
    }

    pub(in crate::privilege) fn grants_write(file: &impl AsFd, owners: &[u32]) -> io::Result<bool> {
        let Some(acl) = read_acl(file)? else {
            return Ok(false);
        };
        let mut index = ACL_FIRST_ENTRY;
        loop {
            let mut entry = null_mut();
            // SAFETY: acl is live and entry is writable storage for a pointer into it.
            if unsafe { acl_get_entry(acl.as_ptr(), index, &mut entry) } != 0 {
                return match Errno::last() {
                    Errno::EINVAL => Ok(false),
                    err => Err(err.into()),
                };
            }
            index = ACL_NEXT_ENTRY;
            let (mut tag, mut mask) = (0, 0);
            // SAFETY: entry belongs to the live ACL and tag is a correctly typed output.
            Errno::result(unsafe { acl_get_tag_type(entry, &mut tag) })?;
            // SAFETY: entry belongs to the live ACL and mask is a correctly typed output.
            Errno::result(unsafe { acl_get_permset_mask_np(entry, &mut mask) })?;
            if tag != ACL_EXTENDED_DENY && mask & !READ_ONLY != 0 && !belongs_to(entry, owners)? {
                return Ok(true);
            }
        }
    }

    fn belongs_to(entry: *mut c_void, users: &[u32]) -> io::Result<bool> {
        // SAFETY: entry belongs to a live extended ACL.
        let qualifier = Allocation::new(unsafe { acl_get_qualifier(entry) })?;
        // SAFETY: The qualifier of an extended ACL entry is an allocated 16-byte UUID.
        let principal = Uuid::from_bytes(unsafe { *qualifier.as_ptr().cast::<[u8; 16]>() });
        for &uid in users {
            if user_uuid(uid)? == principal {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(in crate::privilege) struct ExpectedAcl {
        acl: Allocation,
        text: Option<CString>,
    }

    impl ExpectedAcl {
        pub(in crate::privilege) fn none() -> io::Result<Self> {
            // SAFETY: acl_init takes no pointers.
            let acl = Allocation::new(unsafe { acl_init(0) })?;
            Ok(Self { acl, text: None })
        }

        pub(in crate::privilege) fn read_by(uid: u32) -> io::Result<Self> {
            let user = user_uuid(uid)?;
            let mut entries = "!#acl 1\n".to_owned();
            for (inherit, rights) in [
                ("directory_inherit", "read,execute"),
                ("file_inherit,directory_inherit,only_inherit", "read"),
            ] {
                let _ = writeln!(
                    entries,
                    "user:{user}:::allow,{inherit}:{rights},readattr,readextattr,readsecurity"
                );
            }
            let entries = CString::new(entries)?;
            // SAFETY: entries is a NUL-terminated CString valid until the call returns.
            let acl = Allocation::new(unsafe { acl_from_text(entries.as_ptr()) })?;
            let text = Some(acl.acl_text()?);
            Ok(Self { acl, text })
        }

        pub(in crate::privilege) fn apply(&self, dir: &impl AsFd) -> io::Result<()> {
            // SAFETY: dir is an open descriptor and self owns a live ACL.
            Errno::result(unsafe { acl_set_fd(dir.as_fd().as_raw_fd(), self.acl.as_ptr()) })?;
            Ok(())
        }

        pub(in crate::privilege) fn matches(&self, dir: &impl AsFd) -> io::Result<bool> {
            let text = read_acl(dir)?.map(|acl| acl.acl_text()).transpose()?;
            Ok(text == self.text)
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod mode_only {
    use std::io;
    use std::os::fd::AsFd;

    pub fn has_extended_acl(_file: &impl AsFd) -> io::Result<bool> {
        Ok(false)
    }

    pub(in crate::privilege) fn grants_write(
        _file: &impl AsFd,
        _owners: &[u32],
    ) -> io::Result<bool> {
        Ok(false)
    }

    pub(in crate::privilege) struct ExpectedAcl;

    impl ExpectedAcl {
        pub(in crate::privilege) fn none() -> io::Result<Self> {
            Ok(Self)
        }

        pub(in crate::privilege) fn read_by(_uid: u32) -> io::Result<Self> {
            Ok(Self)
        }

        pub(in crate::privilege) fn apply(&self, _dir: &impl AsFd) -> io::Result<()> {
            Ok(())
        }

        pub(in crate::privilege) fn matches(&self, _dir: &impl AsFd) -> io::Result<bool> {
            Ok(true)
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests;
