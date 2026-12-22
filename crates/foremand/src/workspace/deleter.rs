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

/// Injectable authority for reclaiming workspaces a lane user owns: moving one into the lane's
/// own stage directory, deleting staged entries, and deleting a lane-owned entry in `trash_root`.
pub trait RestrictedWorkspaceDeleter: Send + Sync {
    fn delete_trash_entry(
        &self,
        target_user: &str,
        trash_root: &Path,
        entry: &Path,
    ) -> ForemandResult<()>;
    /// Moves `ws` to `dest` inside `stage_dir` as `target_user`; `Ok(false)` when `ws` is absent.
    fn stage_workspace(
        &self,
        target_user: &str,
        stage_dir: &Path,
        ws: &Path,
        dest: &Path,
    ) -> ForemandResult<bool>;
    fn stage_workspace_and_read_file(
        &self,
        user: &str,
        stage: &Path,
        dest: &Path,
        (ws, _filename): (&Path, &str),
    ) -> ForemandResult<Option<LaneResultFile>> {
        self.stage_workspace(user, stage, ws, dest)
            .map(|staged| staged.then_some(LaneResultFile::Absent))
    }
    /// Moves entries matching `(dir, prefix, keep)` to `dest` inside `stage_dir` as `target_user`.
    /// Names in `keep` are excluded from the prefix match. Returns `Ok(false)` if nothing moved.
    fn stage_matching(
        &self,
        target_user: &str,
        stage_dir: &Path,
        dest: &Path,
        entries: (&Path, &str, &[&str]),
    ) -> ForemandResult<bool>;
    fn delete_staged(&self, target_user: &str, entries: &[&Path]) -> ForemandResult<()>;
    /// Deletes every entry inside `stage_dir` as `target_user`.
    fn sweep_stage(&self, target_user: &str, stage_dir: &Path) -> ForemandResult<()>;
    /// Synchronous deleters finish before staging is admitted. Deleters that
    /// can outlive their caller must exclude this run's names inside the helper.
    fn sweep_stage_excluding(
        &self,
        user: &str,
        stage_dir: &Path,
        _prefix: &str,
    ) -> ForemandResult<()> {
        self.sweep_stage(user, stage_dir)
    }
    /// Returns the members of `paths` that exist, as seen by `target_user`.
    fn existing_paths(&self, target_user: &str, paths: &[&Path]) -> ForemandResult<Vec<PathBuf>>;
    /// Resolves the identity whose staged entries this authority may reclaim.
    fn resolve_user_uid(&self, user: &str) -> Result<Option<u32>, foreman_ipc::IpcError> {
        foreman_ipc::resolve_user_uid(user)
    }
    fn skip_os_user_lookup(&self) -> bool {
        false
    }
}

/// Production deleter running every command as the lane user through the documented sudoers rule.
#[derive(Clone)]
pub struct OsRestrictedWorkspaceDeleter {
    runner: Arc<dyn CommandRunner>,
    skip_user_lookup_for_tests: bool,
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
        }
    }
    /// Dependency-injection seam: constructs a deleter backed by an injectable [`CommandRunner`].
    pub fn with_runner(runner: Arc<dyn CommandRunner>) -> Self {
        Self {
            runner,
            skip_user_lookup_for_tests: true,
        }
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

impl RestrictedWorkspaceDeleter for OsRestrictedWorkspaceDeleter {
    fn skip_os_user_lookup(&self) -> bool {
        self.skip_user_lookup_for_tests
    }
    fn delete_trash_entry(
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

    fn stage_workspace(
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

    fn stage_workspace_and_read_file(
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

    fn stage_matching(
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

    fn delete_staged(&self, user: &str, entries: &[&Path]) -> ForemandResult<()> {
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

    fn sweep_stage(&self, user: &str, stage_dir: &Path) -> ForemandResult<()> {
        self.execute(user, &["sweep", clean_abs_utf8(stage_dir)?])
            .map(drop)
    }

    fn sweep_stage_excluding(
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

    fn existing_paths(&self, user: &str, paths: &[&Path]) -> ForemandResult<Vec<PathBuf>> {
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
