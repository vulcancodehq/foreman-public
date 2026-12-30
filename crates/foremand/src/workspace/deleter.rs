use std::collections::HashSet;
use std::ffi::{CString, OsStr};
use std::fs;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use foreman_runtime::SUDO_BIN_PATH;
use nix::errno::Errno;
use nix::fcntl::AtFlags;
use nix::sys::stat;
use nix::unistd::{self, UnlinkatFlags};

use crate::error::ForemandResult;

use super::paths::{
    clean_abs_utf8, io_path, is_clean_abs_path, open_dir_nofollow, plain_lane_name,
    resolve_restricted_user_uid_gid, validate_restricted_target_user, ws_err,
};
use super::private_files::LaneResultFile;
use super::runner::{
    CommandOutput, CommandRunner, MAX_COMMAND_STDOUT_BYTES, OsCommandRunner, workspace_argv,
};

#[cfg(feature = "test-support")]
type UidLookup = dyn Fn(&str) -> Result<Option<u32>, foreman_ipc::IpcError> + Send + Sync;

/// Reclaims workspaces a lane user owns: moves one into the lane's own stage directory, deletes
/// staged entries, and deletes a lane-owned entry in `trash_root`. Every command runs as the lane
/// user through the documented sudoers rule.
#[derive(Clone)]
pub struct OsRestrictedWorkspaceDeleter {
    runner: Arc<dyn CommandRunner>,
    skip_user_lookup_for_tests: bool,
    #[cfg(feature = "test-support")]
    uid_lookup: Option<Arc<UidLookup>>,
}
impl Default for OsRestrictedWorkspaceDeleter {
    fn default() -> Self {
        Self::new()
    }
}
impl OsRestrictedWorkspaceDeleter {
    pub fn new() -> Self {
        Self {
            runner: Arc::new(OsCommandRunner::default()),
            skip_user_lookup_for_tests: false,
            #[cfg(feature = "test-support")]
            uid_lookup: None,
        }
    }
    /// Dependency-injection seam: constructs a deleter backed by an injectable [`CommandRunner`].
    pub fn with_runner(runner: Arc<dyn CommandRunner>) -> Self {
        Self {
            runner,
            skip_user_lookup_for_tests: true,
            #[cfg(feature = "test-support")]
            uid_lookup: None,
        }
    }
    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn with_uid_lookup_for_tests(
        mut self,
        lookup: impl Fn(&str) -> Result<Option<u32>, foreman_ipc::IpcError> + Send + Sync + 'static,
    ) -> Self {
        self.uid_lookup = Some(Arc::new(lookup));
        self
    }
    /// Resolves the identity whose staged entries this deleter may reclaim.
    pub(super) fn resolve_user_uid(
        &self,
        user: &str,
    ) -> Result<Option<u32>, foreman_ipc::IpcError> {
        #[cfg(feature = "test-support")]
        if let Some(lookup) = &self.uid_lookup {
            return lookup(user);
        }
        foreman_ipc::resolve_user_uid(user)
    }
    pub(super) fn skip_os_user_lookup(&self) -> bool {
        #[cfg(feature = "test-support")]
        if self.uid_lookup.is_some() {
            return false;
        }
        self.skip_user_lookup_for_tests
    }
    fn execute(&self, user: &str, args: &[&str]) -> ForemandResult<CommandOutput> {
        validate_restricted_target_user(user)?;
        if !self.skip_user_lookup_for_tests {
            resolve_restricted_user_uid_gid(user)?;
        }
        let out = self
            .runner
            .run(SUDO_BIN_PATH, &workspace_argv(user, args)?)?;
        if !out.success {
            return Err(ws_err(format!(
                "{} as {user:?} failed: {}",
                args[0], out.stderr
            )));
        }
        Ok(out)
    }
}

fn stage_name<'a>(stage: &Path, path: &'a Path) -> ForemandResult<&'a str> {
    if path.parent() != Some(stage) {
        return Err(ws_err("stage entry is not a direct child"));
    }
    plain_lane_name(
        path.file_name()
            .and_then(OsStr::to_str)
            .ok_or_else(|| ws_err("invalid stage entry"))?,
    )
}

impl OsRestrictedWorkspaceDeleter {
    pub fn delete_trash_entry(
        &self,
        user: &str,
        trash_root: &Path,
        entry: &Path,
    ) -> ForemandResult<()> {
        validate_restricted_target_user(user)?;
        if !self.skip_user_lookup_for_tests {
            let _ = resolve_restricted_user_uid_gid(user)?;
        }
        validate_direct_trash_entry(trash_root, entry)?;
        let trash_file = open_dir_nofollow(trash_root)?;
        let trash_meta = trash_file.metadata().map_err(|e| io_path(trash_root, e))?;
        let euid = unistd::geteuid().as_raw();
        if trash_meta.uid() != euid || (trash_meta.permissions().mode() & 0o022) != 0 {
            return Err(ws_err(format!(
                "trash_root {} must be founder-owned without group/world write",
                trash_root.display()
            )));
        }
        let trash_fd: OwnedFd = trash_file.into();
        let name = entry
            .file_name()
            .ok_or_else(|| ws_err("trash entry has no filename"))?;
        let name_c =
            CString::new(name.as_bytes()).map_err(|_| ws_err("trash name contains NUL"))?;
        match stat::fstatat(&trash_fd, name_c.as_c_str(), AtFlags::AT_SYMLINK_NOFOLLOW) {
            Ok(st) => match st.st_mode & libc::S_IFMT {
                libc::S_IFDIR => {}
                libc::S_IFREG => {
                    return match unistd::unlinkat(
                        &trash_fd,
                        name_c.as_c_str(),
                        UnlinkatFlags::NoRemoveDir,
                    ) {
                        Ok(()) | Err(Errno::ENOENT) => Ok(()),
                        Err(e) => Err(io_path(entry, e.into())),
                    };
                }
                libc::S_IFLNK => return Err(ws_err("refusing to delete symlink")),
                _ => return Err(ws_err("refusing to delete special file")),
            },
            Err(Errno::ENOENT) => return Ok(()),
            Err(e) => return Err(io_path(entry, e.into())),
        }
        self.execute(user, &["empty", clean_abs_utf8(entry)?])?;
        match unistd::unlinkat(&trash_fd, name_c.as_c_str(), UnlinkatFlags::RemoveDir) {
            Ok(()) | Err(Errno::ENOENT) => Ok(()),
            Err(e) => Err(io_path(entry, e.into())),
        }
    }

    /// Moves `ws` to `dest` inside `stage_dir` as `user`; `Ok(false)` when `ws` is absent.
    pub fn stage_workspace(
        &self,
        user: &str,
        stage_dir: &Path,
        ws: &Path,
        dest: &Path,
    ) -> ForemandResult<bool> {
        self.execute(
            user,
            &[
                "stage",
                clean_abs_utf8(stage_dir)?,
                stage_name(stage_dir, dest)?,
                clean_abs_utf8(ws)?,
            ],
        )
        .map(|out| out.last_stdout_line() == Some("staged"))
    }

    pub fn stage_workspace_and_read_file(
        &self,
        user: &str,
        stage_dir: &Path,
        dest: &Path,
        (ws, filename): (&Path, &str),
    ) -> ForemandResult<Option<LaneResultFile>> {
        let out = self.execute(
            user,
            &[
                "stage-read",
                clean_abs_utf8(stage_dir)?,
                stage_name(stage_dir, dest)?,
                clean_abs_utf8(ws)?,
                filename,
            ],
        )?;
        if out.stdout.is_empty() {
            return Ok(None);
        }
        let Some((frame, "staged\n")) = out.stdout.split_once('\n') else {
            return Err(ws_err("invalid stage-read output"));
        };
        Ok(Some(serde_json::from_str(frame)?))
    }

    /// Moves entries matching `(dir, prefix, keep)` to `dest` inside `stage_dir` as `user`.
    /// Names in `keep` are excluded from the prefix match. Returns `Ok(false)` if nothing moved.
    pub fn stage_matching(
        &self,
        user: &str,
        stage_dir: &Path,
        dest: &Path,
        (dir, prefix, keep): (&Path, &str, &[&str]),
    ) -> ForemandResult<bool> {
        let mut args = vec![
            "stage",
            clean_abs_utf8(stage_dir)?,
            stage_name(stage_dir, dest)?,
            clean_abs_utf8(dir)?,
            plain_lane_name(prefix)?,
        ];
        for name in keep {
            args.push(plain_lane_name(name)?);
        }
        self.execute(user, &args)
            .map(|out| out.last_stdout_line() == Some("staged"))
    }

    pub fn delete_staged(&self, user: &str, entries: &[&Path]) -> ForemandResult<()> {
        let Some(entry) = entries.first() else {
            return Ok(());
        };
        let dir = entry
            .parent()
            .ok_or_else(|| ws_err("missing stage directory"))?;
        let mut args = vec!["delete", clean_abs_utf8(dir)?];
        for entry in entries {
            args.push(stage_name(dir, entry)?);
        }
        self.execute(user, &args).map(drop)
    }

    /// Deletes every entry inside `stage_dir` as `user`.
    pub fn sweep_stage(&self, user: &str, stage_dir: &Path) -> ForemandResult<()> {
        self.execute(user, &["sweep", clean_abs_utf8(stage_dir)?])
            .map(drop)
    }

    /// Deletes entries inside `stage_dir` as `user`, except names starting with `prefix`.
    pub fn sweep_stage_excluding(
        &self,
        user: &str,
        stage_dir: &Path,
        prefix: &str,
    ) -> ForemandResult<()> {
        self.execute(
            user,
            &[
                "sweep",
                clean_abs_utf8(stage_dir)?,
                plain_lane_name(prefix)?,
            ],
        )
        .map(drop)
    }

    /// Returns the members of `paths` that exist, as seen by `user`.
    pub fn existing_paths(&self, user: &str, paths: &[&Path]) -> ForemandResult<Vec<PathBuf>> {
        let asked: HashSet<&str> = paths
            .iter()
            .filter_map(|p| clean_abs_utf8(p).ok())
            .filter(|p| !p.contains('\n'))
            .collect();
        if asked.is_empty() {
            return Ok(Vec::new());
        }
        validate_restricted_target_user(user)?;
        if !self.skip_user_lookup_for_tests {
            resolve_restricted_user_uid_gid(user)?;
        }
        let args = workspace_argv(user, &["exists"])?;
        const BATCH_BYTES: usize = MAX_COMMAND_STDOUT_BYTES - 4096;
        let mut found = Vec::new();
        let mut probe = |input: &str| -> ForemandResult<()> {
            let out = self
                .runner
                .run_with_stdin(SUDO_BIN_PATH, &args, input.as_bytes())?;
            if !out.success {
                return Err(ws_err(format!(
                    "workspace check as {user:?} failed: {}",
                    out.stderr
                )));
            }
            found.extend(
                out.stdout
                    .split_terminator('\n')
                    .filter(|line| asked.contains(line))
                    .map(PathBuf::from),
            );
            Ok(())
        };
        let mut input = String::new();
        for path in &asked {
            if path.len() >= BATCH_BYTES {
                return Err(ws_err("workspace path exceeds probe batch limit"));
            }
            if input.len() + path.len() + 1 > BATCH_BYTES {
                probe(&input)?;
                input.clear();
            }
            input.push_str(path);
            input.push('\n');
        }
        probe(&input)?;
        Ok(found)
    }
}

/// Validates that `entry` is a direct child of a non-symlink trash directory.
pub fn validate_direct_trash_entry(trash_root: &Path, entry: &Path) -> ForemandResult<()> {
    if !trash_root.is_absolute() || !entry.is_absolute() {
        return Err(ws_err("trash paths must be absolute"));
    }
    if !is_clean_abs_path(trash_root) || !is_clean_abs_path(entry) {
        return Err(ws_err("trash path contains NUL or traversal segment"));
    }
    let meta = fs::symlink_metadata(trash_root).map_err(|s| io_path(trash_root, s))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(ws_err("trash_root is not a non-symlink dir"));
    }
    let name = entry
        .file_name()
        .ok_or_else(|| ws_err("trash entry has no filename"))?;
    if entry.parent() != Some(trash_root) || name.is_empty() || name == "." || name == ".." {
        return Err(ws_err("trash_entry is not a direct child of trash_root"));
    }
    Ok(())
}
