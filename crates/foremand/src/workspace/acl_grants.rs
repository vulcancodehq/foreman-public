use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use foreman_git::path_guard::{child_stat_nofollow, read_dir_names_at};
use nix::errno::Errno;
use nix::unistd;
use tracing::warn;

use crate::error::ForemandResult;

use super::paths::{
    grant_uid, io_path, open_pinned_subpath, path_utf8, validate_restricted_target_user, ws_err,
};
use super::runner::CommandRunner;

#[cfg(target_os = "macos")]
const CHMOD_BIN_PATH: &str = "/bin/chmod";
#[cfg(not(target_os = "macos"))]
const SETFACL_BIN_PATH: &str = "/usr/bin/setfacl";
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CodeGrant {
    /// List and traverse a shared root. It is not inherited, so the root's private `.auth`
    /// directory stays founder-only.
    Root,
    /// List and traverse a directory, inherited by everything later created below it,
    /// whatever the daemon's umask.
    Dir,
    /// Read a regular file that existed before its directory carried the `Dir` grant.
    File,
}

#[cfg(target_os = "macos")]
fn code_grant_command(user: &str, grant: CodeGrant) -> (&'static str, Vec<String>) {
    let ace = match grant {
        CodeGrant::Root => {
            format!("user:{user} allow list,search,readattr,readextattr,readsecurity")
        }
        CodeGrant::Dir => format!(
            "user:{user} allow list,search,readattr,readextattr,readsecurity,file_inherit,directory_inherit"
        ),
        CodeGrant::File => format!("user:{user} allow read,readattr,readextattr,readsecurity"),
    };
    (CHMOD_BIN_PATH, vec!["--".to_owned(), "+a".to_owned(), ace])
}

#[cfg(not(target_os = "macos"))]
fn code_grant_command(user: &str, grant: CodeGrant) -> (&'static str, Vec<String>) {
    let spec = match grant {
        CodeGrant::Root | CodeGrant::File => format!("u:{user}:rX"),
        CodeGrant::Dir => format!("u:{user}:rX,d:u:{user}:rX"),
    };
    (
        SETFACL_BIN_PATH,
        vec!["-m".to_owned(), spec, "--".to_owned()],
    )
}

const GRANT_BATCH: usize = 256;
const GRANT_VANISH_RETRIES: usize = 3;

fn open_code_dir(root: &Path, dir: &Path) -> io::Result<fs::File> {
    let rel = dir
        .strip_prefix(root)
        .map_err(|_| io::ErrorKind::InvalidInput)?;
    open_pinned_subpath(root, rel).map(fs::File::from)
}

/// Inspect each child before adding its name to an ACL batch. A disappearing
/// entry leaves the walk incomplete, so the next grant retries it.
fn list_code_dir(
    root: &Path,
    dir: &Path,
    dirs: &mut Vec<PathBuf>,
    files: &mut Vec<PathBuf>,
) -> ForemandResult<bool> {
    let fd = match open_code_dir(root, dir) {
        Ok(fd) => fd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(io_path(dir, e)),
    };
    let mut complete = true;
    for name in read_dir_names_at(&fd, dir)? {
        let path = dir.join(OsStr::from_bytes(name.as_bytes()));
        let st = match child_stat_nofollow(&fd, &name) {
            Ok(st) => st,
            Err(Errno::ENOENT) => {
                complete = false;
                continue;
            }
            Err(e) => return Err(io_path(&path, e.into())),
        };
        if path.to_str().is_none() {
            warn!(path = %path.display(), "skipping non-UTF-8 path in lane code grant");
            complete = false;
        } else {
            match st.st_mode & libc::S_IFMT {
                libc::S_IFDIR => dirs.push(path),
                libc::S_IFREG => files.push(path),
                _ => {}
            }
        }
    }
    Ok(complete)
}

type GrantLocks = HashMap<(String, Option<u32>, PathBuf), Arc<Mutex<GrantCache>>>;
type GrantInventory = HashMap<PathBuf, (u64, u64, Option<std::time::SystemTime>)>;
type ParentStamp = (u64, u64, u32, i64, i64);

#[derive(Default)]
struct GrantCache {
    parent: Option<ParentStamp>,
    trees: GrantInventory,
}

fn parent_stamp(root: &Path) -> io::Result<ParentStamp> {
    let m = fs::symlink_metadata(root)?;
    Ok((m.dev(), m.ino(), m.mode(), m.ctime(), m.ctime_nsec()))
}

/// Inventory publication boundaries only, never Git objects or checkout contents.
/// Below a mirror or published base, Foreman creates files in place with inherited
/// ACLs. Renames from elsewhere need an explicit walk, even under a known owner.
fn code_inventory(dir: &Path) -> ForemandResult<GrantInventory> {
    let mut inventory = GrantInventory::new();
    let mut pending = vec![(dir.to_owned(), if dir.ends_with("bases") { 3 } else { 2 })];
    while let Some((path, depth)) = pending.pop() {
        let fd = match open_code_dir(dir, &path) {
            Ok(fd) => fd,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(io_path(&path, e)),
        };
        let meta = fd.metadata()?;
        if depth > 0 {
            for name in read_dir_names_at(&fd, &path)? {
                match child_stat_nofollow(&fd, &name) {
                    Ok(st) if st.st_mode & libc::S_IFMT == libc::S_IFDIR => {
                        pending.push((path.join(OsStr::from_bytes(name.as_bytes())), depth - 1))
                    }
                    Ok(_) | Err(Errno::ENOENT) => {}
                    Err(e) => return Err(io_path(&path, e.into())),
                }
            }
        }
        inventory.insert(path, (meta.dev(), meta.ino(), meta.created().ok()));
    }
    Ok(inventory)
}

pub(super) type DirectoryId = (u64, u64);
#[cfg(feature = "test-support")]
type DirectoryIdentity = dyn Fn(&Path) -> io::Result<DirectoryId> + Send + Sync;

fn directory_id(path: &Path) -> io::Result<DirectoryId> {
    let meta = fs::metadata(path)?;
    Ok((meta.dev(), meta.ino()))
}

/// Validate the entire layout before any grant. The common parent gets a
/// non-inheriting traversal grant, so neither its .auth nor a nested private
/// root may lie in an inherited tree. Check even when .auth does not exist yet.
fn validated_code_dirs(
    code_dirs: &[&Path],
    identity: impl Fn(&Path) -> io::Result<DirectoryId>,
) -> ForemandResult<Vec<PathBuf>> {
    let mut dirs = Vec::with_capacity(code_dirs.len());
    for &path in code_dirs {
        ensure_founder_dir(path)?;
        dirs.push(path.canonicalize().map_err(|e| io_path(path, e))?);
    }
    // realpath does not collapse bind mounts.
    let mut ids = DirectoryIdentities::default();
    for (i, dir) in dirs.iter().enumerate() {
        if !ids.code.insert(identity(dir)?) {
            return Err(ws_err("aliased code roots"));
        }
        for ancestor in dir.ancestors().skip(1) {
            ids.ancestors.insert(identity(ancestor)?);
        }
        let parent = dir
            .parent()
            .ok_or_else(|| ws_err("code directory has no parent"))?;
        let auth = parent.join(".auth");
        let auth = match auth.canonicalize() {
            Ok(existing) => {
                ids.private.insert(identity(&existing)?);
                existing
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => auth,
            Err(e) => return Err(io_path(&auth, e)),
        };
        if dirs.iter().enumerate().any(|(j, other)| {
            (i != j && other.starts_with(dir))
                || other.starts_with(&auth)
                || auth.starts_with(other)
        }) {
            return Err(ws_err(format!(
                "overlapping code or authentication roots at {}",
                dir.display()
            )));
        }
    }
    ids.check()?;
    Ok(dirs)
}

#[derive(Default)]
struct DirectoryIdentities {
    code: HashSet<DirectoryId>,
    private: HashSet<DirectoryId>,
    ancestors: HashSet<DirectoryId>,
}

impl DirectoryIdentities {
    fn check(&self) -> ForemandResult<()> {
        if !self.code.is_disjoint(&self.ancestors)
            || !self.private.is_disjoint(&self.ancestors)
            || !self.code.is_disjoint(&self.private)
        {
            return Err(ws_err("aliased code or authentication directory"));
        }
        Ok(())
    }
}

fn ensure_founder_dir(dir: &Path) -> ForemandResult<()> {
    match fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(io_path(dir, e)),
    }
    let meta = fs::symlink_metadata(dir).map_err(|e| io_path(dir, e))?;
    if meta.file_type().is_symlink() || !meta.is_dir() || meta.uid() != unistd::geteuid().as_raw() {
        return Err(ws_err(format!(
            "code directory {} must be a founder-owned non-symlink directory",
            dir.display()
        )));
    }
    Ok(())
}

type UserLookup = fn(&str) -> Result<Option<u32>, foreman_ipc::IpcError>;

#[derive(Clone)]
pub(super) struct CodeGrants {
    runner: Arc<dyn CommandRunner>,
    locks: Arc<Mutex<GrantLocks>>,
    optional_user: Option<String>,
    lookup: Option<UserLookup>,
    #[cfg(feature = "test-support")]
    directory_id: Arc<DirectoryIdentity>,
}

impl CodeGrants {
    pub(super) fn new(
        runner: Arc<dyn CommandRunner>,
        optional_user: Option<String>,
        lookup: Option<UserLookup>,
    ) -> Self {
        Self {
            runner,
            locks: Arc::default(),
            optional_user,
            lookup,
            #[cfg(feature = "test-support")]
            directory_id: Arc::new(directory_id),
        }
    }

    #[cfg(feature = "test-support")]
    pub(super) fn set_directory_identity(
        &mut self,
        identity: impl Fn(&Path) -> io::Result<DirectoryId> + Send + Sync + 'static,
    ) {
        self.directory_id = Arc::new(identity);
    }

    /// Returns whether every grant was already in place.
    pub(super) fn grant(&self, user: &str, code_dirs: &[&Path]) -> ForemandResult<bool> {
        validate_restricted_target_user(user)?;
        let uid = if let Some(lookup) = self.lookup {
            let Some(uid) = grant_uid(
                user,
                self.optional_user.as_deref() == Some(user),
                lookup(user),
            )?
            else {
                return Ok(true);
            };
            Some(uid)
        } else {
            None
        };
        #[cfg(feature = "test-support")]
        let identity = self.directory_id.as_ref();
        #[cfg(not(feature = "test-support"))]
        let identity = directory_id;
        let dirs = validated_code_dirs(code_dirs, identity)?;
        let mut in_place = true;
        for (&configured, dir) in code_dirs.iter().zip(dirs) {
            let root = dir
                .parent()
                .ok_or_else(|| ws_err("code directory has no parent"))?;
            let lock = self
                .locks
                .lock()
                .map_err(|_| ws_err("grant registry poisoned"))?
                .entry((user.to_owned(), uid, root.to_owned()))
                .or_default()
                .clone();
            let mut cache = lock.lock().map_err(|_| ws_err("grant interrupted"))?;
            in_place &= self.refresh_parent(user, configured, root, &mut cache)?;
            in_place &= self.refresh_tree(user, configured, &dir, &mut cache.trees)?;
        }
        Ok(in_place)
    }

    fn refresh_parent(
        &self,
        user: &str,
        configured: &Path,
        root: &Path,
        cache: &mut GrantCache,
    ) -> ForemandResult<bool> {
        // chmod can clear the POSIX ACL mask without changing the directory's identity.
        let in_place = cache.parent == Some(parent_stamp(root)?);
        if !in_place {
            let parent = configured
                .parent()
                .ok_or_else(|| ws_err("code directory has no parent"))?;
            if !self.run_code_grant(user, &[parent.to_owned()], CodeGrant::Root)? {
                return Err(ws_err("code root vanished"));
            }
            cache.parent = Some(parent_stamp(root)?);
        }
        Ok(in_place)
    }

    fn refresh_tree(
        &self,
        user: &str,
        configured: &Path,
        dir: &Path,
        seen: &mut GrantInventory,
    ) -> ForemandResult<bool> {
        let now = code_inventory(dir)?;
        let changed = |path: &Path| now.get(path).is_some_and(|id| seen.get(path) != Some(id));
        let (mut complete, mut in_place) = (true, true);
        for path in now.keys() {
            if changed(path) && !path.ancestors().skip(1).any(changed) {
                let suffix = path.strip_prefix(dir).map_err(|e| ws_err(e.to_string()))?;
                let target = if suffix.as_os_str().is_empty() {
                    configured.to_owned()
                } else {
                    configured.join(suffix)
                };
                in_place = false;
                complete &= self.grant_code_tree(user, configured, &target)?;
            }
        }
        if complete {
            seen.retain(|p, _| !p.starts_with(dir));
            seen.extend(now);
        }
        Ok(in_place)
    }

    /// Applies `grant` to `paths` in batches and returns whether every path was granted. A
    /// batch that fails is retried without the entries that vanished meanwhile; it fails for
    /// good when nothing vanished.
    fn run_code_grant(
        &self,
        user: &str,
        paths: &[PathBuf],
        grant: CodeGrant,
    ) -> ForemandResult<bool> {
        let (program, flags) = code_grant_command(user, grant);
        let mut all_granted = true;
        for batch in paths.chunks(GRANT_BATCH) {
            let mut pending: Vec<&Path> = batch.iter().map(PathBuf::as_path).collect();
            for attempt in 1.. {
                let mut args = flags.clone();
                for path in &pending {
                    args.push(path_utf8(path)?.to_owned());
                }
                let out = self.runner.run(program, &args)?;
                if out.success {
                    break;
                }
                let before = pending.len();
                pending.retain(|p| fs::symlink_metadata(p).is_ok());
                all_granted &= pending.len() == before;
                if pending.is_empty() {
                    break;
                }
                if pending.len() == before || attempt == GRANT_VANISH_RETRIES {
                    return Err(ws_err(format!(
                        "granting {user:?} read access to {}: {}",
                        pending[0].display(),
                        out.stderr
                    )));
                }
            }
        }
        Ok(all_granted)
    }
    /// Grants `top` and everything below it, breadth-first, never following a symlink. Each
    /// batch of directories is granted before it is read, so whatever a directory holds when
    /// read is granted in turn and whatever is created in it later inherits the grant. Returns
    /// whether the walk was complete: nothing vanished or was skipped.
    fn grant_code_tree(&self, user: &str, root: &Path, top: &Path) -> ForemandResult<bool> {
        let mut complete = true;
        let (mut level, mut files) = (vec![top.to_path_buf()], Vec::new());
        while !level.is_empty() {
            let mut next = Vec::new();
            for batch in level.chunks(GRANT_BATCH) {
                complete &= self.run_code_grant(user, batch, CodeGrant::Dir)?;
                for dir in batch {
                    complete &= list_code_dir(root, dir, &mut next, &mut files)?;
                }
            }
            level = next;
        }
        complete &= self.run_code_grant(user, &files, CodeGrant::File)?;
        Ok(complete)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grant_requires_primary_and_skips_only_absent_routed_user() {
        let runner = Arc::new(super::super::runner::OsCommandRunner::default());
        for (lookup, optional_allowed) in [
            (
                (|_: &str| Err(io::Error::other("lookup failed").into())) as UserLookup,
                false,
            ),
            ((|_: &str| Ok(None)) as UserLookup, true),
        ] {
            let grants = CodeGrants::new(runner.clone(), Some("routed".into()), Some(lookup));
            assert!(grants.grant("primary", &[]).is_err());
            assert_eq!(grants.grant("routed", &[]).is_ok(), optional_allowed);
        }
    }
}
