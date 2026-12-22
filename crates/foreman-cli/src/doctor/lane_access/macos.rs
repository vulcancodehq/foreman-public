use std::ffi::{CString, c_char, c_int, c_void};
use std::fs::Metadata;
use std::io;
use std::path::Path;
use std::ptr::{NonNull, null_mut};

use nix::errno::Errno;

use super::LaneIdentity;

pub(super) type Uuid = [u8; 16];
type AclPtr = *mut c_void;
const ACL_TYPE_EXTENDED: c_int = 0x100;
const ACL_FIRST_ENTRY: c_int = 0;
const ACL_NEXT_ENTRY: c_int = -1;
const ACL_EXTENDED_ALLOW: c_int = 1;
const ACL_EXTENDED_DENY: c_int = 2;
const ACL_ENTRY_ONLY_INHERIT: c_int = 1 << 8;
const ACL_LIST_DIRECTORY: u64 = 1 << 1;
const ACL_SEARCH: u64 = 1 << 3;

unsafe extern "C" {
    fn acl_get_file(path: *const c_char, kind: c_int) -> AclPtr;
    fn acl_free(value: AclPtr) -> c_int;
    fn acl_get_entry(acl: AclPtr, index: c_int, entry: *mut AclPtr) -> c_int;
    fn acl_get_flagset_np(entry: AclPtr, flags: *mut AclPtr) -> c_int;
    fn acl_get_flag_np(flags: AclPtr, flag: c_int) -> c_int;
    fn acl_get_permset_mask_np(entry: AclPtr, mask: *mut u64) -> c_int;
    fn acl_get_tag_type(entry: AclPtr, tag: *mut c_int) -> c_int;
    fn acl_get_qualifier(entry: AclPtr) -> AclPtr;
    fn mbr_gid_to_uuid(gid: libc::gid_t, uuid: *mut u8) -> c_int;
    fn mbr_uid_to_uuid(uid: libc::uid_t, uuid: *mut u8) -> c_int;
    fn mbr_check_membership(user: *const u8, group: *const u8, member: *mut c_int) -> c_int;
}

struct AclAllocation(NonNull<c_void>);

impl Drop for AclAllocation {
    fn drop(&mut self) {
        // SAFETY: The pointer is a unique allocation returned by acl_get_file or acl_get_qualifier.
        unsafe { acl_free(self.0.as_ptr()) };
    }
}

pub(super) fn user_uuid(uid: u32) -> io::Result<Uuid> {
    let mut uuid = [0; 16];
    // SAFETY: The call writes the 16-byte UUID into the live uuid buffer.
    let rc = unsafe { mbr_uid_to_uuid(uid, uuid.as_mut_ptr()) };
    if rc == 0 {
        Ok(uuid)
    } else {
        Err(io::Error::from_raw_os_error(rc))
    }
}

pub(super) fn permits(
    path: &Path,
    meta: &Metadata,
    lane: &LaneIdentity,
    wanted: u8,
) -> io::Result<bool> {
    let path = CString::new(path.as_os_str().as_encoded_bytes())?;
    // SAFETY: path is a NUL-terminated CString valid until the call returns.
    let acl = unsafe { acl_get_file(path.as_ptr(), ACL_TYPE_EXTENDED) };
    let remaining = match NonNull::new(acl) {
        Some(acl) => {
            let allocation = AclAllocation(acl);
            match remaining_permissions(&allocation, &lane.uuid, wanted)? {
                Some(remaining) => remaining,
                None => return Ok(false),
            }
        }
        None if matches!(Errno::last(), Errno::ENOENT | Errno::ENOTSUP) => wanted,
        None => return Err(io::Error::last_os_error()),
    };
    if remaining == 0 {
        Ok(true)
    } else {
        lane.mode_access(meta, remaining)
    }
}

fn remaining_permissions(acl: &AclAllocation, user: &Uuid, wanted: u8) -> io::Result<Option<u8>> {
    let mut remaining = wanted;
    let mut cursor = ACL_FIRST_ENTRY;
    while remaining != 0 {
        let mut entry = null_mut();
        // SAFETY: acl owns a live ACL; entry is writable pointer storage for that ACL's entry.
        if unsafe { acl_get_entry(acl.0.as_ptr(), cursor, &mut entry) } != 0 {
            if Errno::last() == Errno::EINVAL {
                return Ok(Some(remaining));
            }
            return Err(io::Error::last_os_error());
        }
        cursor = ACL_NEXT_ENTRY;
        let (tag, bits) = entry_rights(entry)?;
        let requested = match tag {
            ACL_EXTENDED_ALLOW => remaining,
            ACL_EXTENDED_DENY => wanted,
            _ => continue,
        };
        if bits & requested == 0 || !matches_principal(entry, user)? {
            continue;
        }
        match tag {
            ACL_EXTENDED_ALLOW => remaining &= !bits,
            ACL_EXTENDED_DENY => return Ok(None),
            _ => return Err(io::ErrorKind::InvalidData.into()),
        }
    }
    Ok(Some(remaining))
}

fn entry_rights(entry: AclPtr) -> io::Result<(c_int, u8)> {
    let mut flags = null_mut();
    let mut mask = 0_u64;
    let mut tag = 0;
    // SAFETY: entry belongs to a live ACL. The output pointers refer to correctly typed
    // stack storage, and the borrowed flag set stays live for the acl_get_flag_np call.
    unsafe {
        if acl_get_flagset_np(entry, &mut flags) != 0 {
            return Err(io::Error::last_os_error());
        }
        match acl_get_flag_np(flags, ACL_ENTRY_ONLY_INHERIT) {
            0 => {}
            1 => return Ok((tag, 0)),
            _ => return Err(io::Error::last_os_error()),
        }
        if acl_get_permset_mask_np(entry, &mut mask) != 0 || acl_get_tag_type(entry, &mut tag) != 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    let bits = (u8::from(mask & ACL_LIST_DIRECTORY != 0) * 0o4) | u8::from(mask & ACL_SEARCH != 0);
    Ok((tag, bits))
}

fn matches_principal(entry: AclPtr, user: &Uuid) -> io::Result<bool> {
    // SAFETY: entry belongs to a live extended ACL. The qualifier is an allocated UUID on success.
    let qualifier = unsafe { acl_get_qualifier(entry) };
    let qualifier = AclAllocation(NonNull::new(qualifier).ok_or_else(io::Error::last_os_error)?);
    let group = qualifier.0.as_ptr().cast::<u8>();
    // SAFETY: group has 16 bytes until qualifier drops, and user has 16 bytes.
    if unsafe { std::slice::from_raw_parts(group, 16) } == user {
        return Ok(true);
    }
    // SAFETY: group points to a live allocated UUID, which is exactly 16 bytes.
    membership(user, unsafe { &*group.cast::<Uuid>() })
}

pub(super) fn in_group(user: &Uuid, gid: u32) -> io::Result<bool> {
    let mut uuid = [0; 16];
    // SAFETY: The call writes the 16-byte group UUID into the live uuid buffer.
    let rc = unsafe { mbr_gid_to_uuid(gid, uuid.as_mut_ptr()) };
    if rc == 0 {
        membership(user, &uuid)
    } else {
        Err(io::Error::from_raw_os_error(rc))
    }
}

fn membership(user: &Uuid, group: &Uuid) -> io::Result<bool> {
    let mut member = 0;
    // SAFETY: Both 16-byte UUID buffers and the writable membership output outlive the call.
    let rc = unsafe { mbr_check_membership(user.as_ptr(), group.as_ptr(), &mut member) };
    match rc {
        0 => Ok(member != 0),
        libc::ENOENT => Ok(false),
        _ => Err(io::Error::from_raw_os_error(rc)),
    }
}

#[cfg(test)]
#[path = "../../../tests/integration/doctor_macos_acl.rs"]
mod tests;
