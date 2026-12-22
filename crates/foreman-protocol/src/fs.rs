#[cfg(feature = "test-support")]
use std::{fs, io, os::unix::fs::MetadataExt, sync::OnceLock};

#[cfg(feature = "test-support")]
static TRUSTED_TEST_DIRS: OnceLock<Vec<(u64, u64)>> = OnceLock::new();

/// Records the canonical process temp directory and its ancestors by device and inode.
/// The first successful registration lasts for the process.
#[cfg(feature = "test-support")]
pub fn trust_process_temp_dir() -> io::Result<()> {
    if TRUSTED_TEST_DIRS.get().is_some() {
        return Ok(());
    }

    let temp_dir = std::env::temp_dir().canonicalize()?;
    let mut identities = Vec::new();
    for path in temp_dir.ancestors() {
        let metadata = fs::symlink_metadata(path)?;
        if !metadata.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                format!("{} must be a directory", path.display()),
            ));
        }
        identities.push((metadata.dev(), metadata.ino()));
    }
    let _ = TRUSTED_TEST_DIRS.set(identities);
    Ok(())
}

/// Checks whether this directory identity was registered in the current process.
#[inline]
pub fn is_trusted_test_dir(dev: u64, ino: u64) -> bool {
    #[cfg(feature = "test-support")]
    {
        TRUSTED_TEST_DIRS
            .get()
            .is_some_and(|identities| identities.contains(&(dev, ino)))
    }
    #[cfg(not(feature = "test-support"))]
    {
        let _ = (dev, ino);
        false
    }
}

pub const fn is_trusted_macos_system_group_dir(uid: u32, gid: u32, mode: u32) -> bool {
    cfg!(target_os = "macos") && uid == 0 && (gid == 0 || gid == 1) && (mode & 0o002) == 0
}

/// Tests whether the owner and permissions are trusted for an ancestor directory.
/// Sticky directories can be shared. macOS also permits root-owned system group directories.
pub const fn is_trusted_ancestor_meta(
    uid: u32,
    gid: u32,
    mode: u32,
    allowed_uid: Option<u32>,
) -> bool {
    if uid != 0 && !matches!(allowed_uid, Some(u) if u == uid) {
        return false;
    }
    mode & 0o1000 != 0
        || mode & 0o002 == 0
            && (mode & 0o020 == 0 || is_trusted_macos_system_group_dir(uid, gid, mode))
}
