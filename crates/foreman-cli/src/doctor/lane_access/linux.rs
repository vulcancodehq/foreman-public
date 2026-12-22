use std::ffi::CString;
use std::fs::Metadata;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use nix::errno::Errno;

use super::LaneIdentity;

const ACL_USER_OBJ: u16 = 0x01;
const ACL_USER: u16 = 0x02;
const ACL_GROUP_OBJ: u16 = 0x04;
const ACL_GROUP: u16 = 0x08;
const ACL_MASK: u16 = 0x10;
const ACL_OTHER: u16 = 0x20;

pub(super) fn permits(
    path: &Path,
    meta: &Metadata,
    lane: &LaneIdentity,
    wanted: u8,
) -> io::Result<bool> {
    let path = CString::new(path.as_os_str().as_encoded_bytes())?;
    let Some(acl) = read_acl(&path)? else {
        return lane.mode_access(meta, wanted);
    };
    acl_permits(&acl, meta.uid(), meta.gid(), lane, wanted)
}

fn read_acl(path: &CString) -> io::Result<Option<Vec<u8>>> {
    let name = c"system.posix_acl_access";
    let mut bytes = vec![0; 512];
    loop {
        // SAFETY: Both strings are NUL-terminated and bytes has len writable bytes for the call.
        let read = unsafe {
            libc::getxattr(
                path.as_ptr(),
                name.as_ptr(),
                bytes.as_mut_ptr().cast(),
                bytes.len(),
            )
        };
        if read >= 0 {
            bytes.truncate(read as usize);
            return Ok(Some(bytes));
        }
        let err = Errno::last();
        match err {
            Errno::ENODATA | Errno::ENOTSUP => return Ok(None),
            Errno::ERANGE if bytes.len() < 65_536 => bytes.resize(bytes.len() * 2, 0),
            _ => return Err(err.into()),
        }
    }
}

fn acl_permits(
    bytes: &[u8],
    owner: u32,
    group: u32,
    lane: &LaneIdentity,
    wanted: u8,
) -> io::Result<bool> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid system.posix_acl_access",
        )
    };
    // Linux's posix_acl_xattr uses a little-endian v2 header and eight-byte entries.
    let payload = bytes
        .strip_prefix(&2_u32.to_le_bytes())
        .ok_or_else(invalid)?;
    let (entries, []) = payload.as_chunks::<8>() else {
        return Err(invalid());
    };
    let mut matching_group = None;
    let mut matching_user = None;
    let mut mask = 0o7;
    let mut other = 0;
    for &[lo, hi, perm, reserved, a, b, c, d] in entries {
        let tag = u16::from_le_bytes([lo, hi]);
        let id = u32::from_le_bytes([a, b, c, d]);
        if reserved != 0 || perm > 0o7 {
            return Err(invalid());
        }
        match tag {
            ACL_USER_OBJ if owner == lane.uid => return Ok(perm & wanted == wanted),
            ACL_USER if lane.uid == id => matching_user = Some(perm),
            ACL_GROUP_OBJ | ACL_GROUP => {
                if lane.in_group(if tag == ACL_GROUP_OBJ { group } else { id })? {
                    let allowed = perm & wanted == wanted;
                    matching_group = Some(matching_group.unwrap_or(false) || allowed);
                }
            }
            ACL_MASK => mask = perm,
            ACL_OTHER => other = perm,
            _ => {}
        }
    }
    Ok(if let Some(perm) = matching_user {
        perm & mask & wanted == wanted
    } else if let Some(allowed) = matching_group {
        allowed && mask & wanted == wanted
    } else {
        other & wanted == wanted
    })
}

#[cfg(test)]
#[path = "../../../tests/integration/doctor_posix_acl.rs"]
mod tests;
