use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use foreman_git::path_guard::{open_child_dir, open_partition, open_pinned_dir};
use foreman_git::{GitError, validate_commit_sha};
use foreman_protocol::LaneAccount;
use foreman_runtime::{PrivilegeStrategy, SUDO_BIN_PATH};
use nix::errno::Errno;
use nix::fcntl::AtFlags;
use nix::sys::stat::{self, Mode};
use nix::unistd::{self, AccessFlags, Gid, Uid};

use crate::config::{LaneIdentityPolicy, WorkspaceProvisioningMode};
use crate::error::{ForemandError, ForemandResult};
use crate::harness::resolve_lane_home;

use super::WORKSPACE_OP_ALREADY_EXISTS;
use super::acl_grants::CodeGrants;
use super::checkout::{
    CheckoutRequest, RestrictedGitCheckout, monotonic_ms, provision_checkout, validate_helper_path,
};
use super::lane_exec::read_model_env;
use super::ownership::{
    chown_tree_pinned, ensure_intermediate_dirs_traversable, verify_ancestors_traversable,
    verify_pinned_workspace_and_git,
};
use super::paths::{
    account_relative, clean_abs_utf8, errno_err, io_path, resolve_restricted_user_uid_gid,
    resolve_workspace_rel, validate_restricted_target_user, ws_err,
};
use super::private_files::{
    lane_private_dir, validate_safe_lane_filename, write_local_private_file,
};
use super::reclaim::WorkspaceReclaimManager;
use super::runner::{CommandOutput, CommandRunner, OsCommandRunner, workspace_argv};
use super::staging::STAGE_DIR_NAME;

/// Strategy ensuring a lane workspace is created/owned, traversable, and writable by the lane user.
pub trait WorkspaceAccessPreparer: Send + Sync {
    /// Writes the launcher file `(dir, filename, contents)` and checks, as the lane, the
    /// `credential_keys` of the lane account's own model credential file. Returns the launcher
    /// path and the account home whose file the lane reads again when it starts. A lane that runs
    /// as the current user has no separate account, so it gets no home.
    fn write_launcher_file(
        &self,
        file: (&Path, &str, &[u8]),
        workspaces_root: &Path,
        privilege: &PrivilegeStrategy,
        _credential_keys: &[&str],
    ) -> ForemandResult<(PathBuf, Option<PathBuf>)> {
        self.write_lane_private_file(file, workspaces_root, privilege)
            .map(|path| (path, None))
    }
    fn provision_workspace_for_privilege(
        &self,
        _ws: &Path,
        _workspaces_root: &Path,
        _git: Option<RestrictedGitCheckout<'_>>,
        _privilege: &PrivilegeStrategy,
    ) -> ForemandResult<bool> {
        Ok(false)
    }
    fn prepare_restricted_resume(
        &self,
        _ws: &Path,
        _root: &Path,
        _identity: (LaneAccount, &str),
        _mode: WorkspaceProvisioningMode,
    ) -> ForemandResult<()> {
        Err(ws_err("restricted workspace resume unavailable"))
    }

    fn prepare_workspace_access(
        &self,
        ws: &Path,
        root: &Path,
        privilege: &PrivilegeStrategy,
    ) -> ForemandResult<()>;

    /// Lets `lane_user` read the repository code kept in each of `code_dirs` (the mirrors and
    /// base-tree directories), and traverse their founder-only parent roots. Run on a blocking worker.
    fn grant_lane_code_access(&self, _lane_user: &str, _code_dirs: &[&Path]) -> ForemandResult<()> {
        Ok(())
    }

    /// Atomically writes a private mode-`0600` file owned by the lane's execution account inside
    /// `dir` (confined strictly inside `workspaces_root`, never exposing file contents in `argv`).
    fn write_lane_private_file(
        &self,
        (dir, filename, contents): (&Path, &str, &[u8]),
        workspaces_root: &Path,
        privilege: &PrivilegeStrategy,
    ) -> ForemandResult<PathBuf> {
        write_local_private_file(dir, filename, contents, workspaces_root, privilege)
    }
}

/// Production OS workspace access preparer supporting account-partitioned `sudo -n -u`
/// provisioning (`RestrictedUsers`) and descriptor-pinned recursive ownership transfer (`DropUidGid`).
#[derive(Clone)]
pub struct OsWorkspaceAccessPreparer {
    runner: Arc<dyn CommandRunner>,
    provision_helper: Option<PathBuf>,
    grants: CodeGrants,
    skip_user_lookup_for_tests: bool,
    #[cfg(feature = "test-support")]
    lane_home_override: Option<PathBuf>,
}
impl Default for OsWorkspaceAccessPreparer {
    fn default() -> Self {
        Self::new(None)
    }
}
impl OsWorkspaceAccessPreparer {
    pub fn new(provision_helper: Option<PathBuf>) -> Self {
        Self::for_policy(provision_helper, &LaneIdentityPolicy::default())
    }
    pub fn for_policy(provision_helper: Option<PathBuf>, policy: &LaneIdentityPolicy) -> Self {
        let runner = OsCommandRunner::default();
        let (optional_user, runner) = match policy {
            LaneIdentityPolicy::RestrictedUsers {
                primary_user,
                routed_user,
                signal_authority,
                ..
            } => (
                (primary_user != routed_user).then(|| routed_user.clone()),
                runner.with_signal_authority(signal_authority.clone()),
            ),
            _ => (None, runner),
        };
        let runner = Arc::new(runner);
        let grants = CodeGrants::new(
            runner.clone(),
            optional_user,
            Some(foreman_ipc::resolve_user_uid),
        );
        Self {
            runner,
            provision_helper,
            grants,
            skip_user_lookup_for_tests: false,
            #[cfg(feature = "test-support")]
            lane_home_override: None,
        }
    }
    /// Dependency-injection seam: constructs a preparer backed by an injectable [`CommandRunner`].
    pub fn with_runner_for_tests(
        runner: Arc<dyn CommandRunner>,
        provision_helper: Option<PathBuf>,
    ) -> Self {
        let grants = CodeGrants::new(runner.clone(), None, None);
        Self {
            runner,
            provision_helper,
            grants,
            skip_user_lookup_for_tests: true,
            #[cfg(feature = "test-support")]
            lane_home_override: None,
        }
    }
    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn with_code_directory_identity_for_tests(
        mut self,
        identity: impl Fn(&Path) -> std::io::Result<(u64, u64)> + Send + Sync + 'static,
    ) -> Self {
        self.grants.set_directory_identity(identity);
        self
    }

    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn with_lane_home_for_tests(mut self, home: PathBuf) -> Self {
        self.lane_home_override = Some(home);
        self
    }

    fn launcher_home(&self, privilege: &PrivilegeStrategy) -> ForemandResult<Option<PathBuf>> {
        if matches!(privilege, PrivilegeStrategy::CurrentUser) {
            return Ok(None);
        }
        #[cfg(feature = "test-support")]
        if let Some(home) = &self.lane_home_override {
            return Ok(Some(home.clone()));
        }
        resolve_lane_home(privilege).map(Some)
    }

    fn lookup_uid_gid(&self, user: &str) -> ForemandResult<Option<(u32, u32)>> {
        if self.skip_user_lookup_for_tests {
            return Ok(None);
        }
        Ok(Some(resolve_restricted_user_uid_gid(user)?))
    }
    /// Writes a lane-private file as `user`, also checking its model credentials in that one
    /// command when `model_env` names the account's home and the wanted credential keys.
    fn write_private_as_lane(
        &self,
        user: &str,
        (dir, filename, contents): (&Path, &str, &[u8]),
        workspaces_root: &Path,
        model_env: Option<(&Path, &[&str])>,
    ) -> ForemandResult<PathBuf> {
        validate_safe_lane_filename(filename)?;
        validate_restricted_target_user(user)?;
        let (canon_root, rel) = lane_private_dir(dir, workspaces_root)?;
        let account = canon_root.join(rel.iter().next().ok_or_else(|| ws_err("missing account"))?);
        let path = canon_root.join(rel);
        let length = contents.len().to_string();
        let mut op = vec![
            "private",
            clean_abs_utf8(&account)?,
            clean_abs_utf8(&path)?,
            filename,
            &length,
        ];
        if let Some((home, keys)) = model_env {
            op.push(clean_abs_utf8(home)?);
            op.extend(keys);
        }
        let out = self
            .runner
            .run_with_stdin(SUDO_BIN_PATH, &workspace_argv(user, &op)?, contents)
            .map_err(|err| workspace_op_error("private", err))?;
        if !out.success {
            return Err(workspace_op_failure("private", &out.stderr));
        }
        Ok(dir.join(filename))
    }

    fn run_workspace_op(&self, user: &str, args: &[&str]) -> ForemandResult<CommandOutput> {
        validate_restricted_target_user(user)?;
        let step = args.first().copied().unwrap_or("unknown");
        self.runner
            .run(SUDO_BIN_PATH, &workspace_argv(user, args)?)
            .map_err(|err| workspace_op_error(step, err))
    }

    fn resume_as_lane(
        &self,
        user: &str,
        account: &Path,
        ws: &Path,
        mode: ResumeMode,
    ) -> ForemandResult<()> {
        let out = self.run_workspace_op(
            user,
            &[
                "resume",
                clean_abs_utf8(account)?,
                mode.as_str(),
                clean_abs_utf8(ws)?,
            ],
        )?;
        if out.success {
            return Ok(());
        }
        if out.last_stdout_line() == Some("missing") {
            return Err(ws_err(format!(
                "workspace {} no longer exists",
                ws.display()
            )));
        }
        Err(workspace_op_failure("resume", &out.stderr))
    }
}

fn verify_account_root_isolated(
    account_root: &Path,
    target_user: &str,
    expected_uid: Option<u32>,
) -> ForemandResult<()> {
    let meta = fs::symlink_metadata(account_root)
        .ok()
        .filter(|m| m.is_dir())
        .ok_or_else(|| {
            ws_err(format!(
                "per-account workspace root {root} must exist as a non-symlink directory owned by {target_user:?} with mode 0700; create it with `sudo install -d -o {target_user} -m 0700 {root}`",
                root = account_root.display()
            ))
        })?;
    let mode = meta.permissions().mode() & 0o7777;
    if (mode & 0o077) != 0 {
        return Err(ws_err(format!(
            "per-account workspace root {} has unsafe mode {:04o}; expected 0700",
            account_root.display(),
            mode
        )));
    }
    if let Some(uid) = expected_uid
        && meta.uid() != uid
    {
        return Err(ws_err(format!(
            "per-account workspace root {} is owned by uid {}; expected {target_user:?} (uid {uid})",
            account_root.display(),
            meta.uid()
        )));
    }
    Ok(())
}

impl WorkspaceAccessPreparer for OsWorkspaceAccessPreparer {
    fn write_launcher_file(
        &self,
        file: (&Path, &str, &[u8]),
        workspaces_root: &Path,
        privilege: &PrivilegeStrategy,
        credential_keys: &[&str],
    ) -> ForemandResult<(PathBuf, Option<PathBuf>)> {
        let home = self.launcher_home(privilege)?;
        let path = match (privilege, &home) {
            (PrivilegeStrategy::SudoOnce { target_user, .. }, Some(home)) => {
                let model_env = Some((home.as_path(), credential_keys));
                self.write_private_as_lane(target_user, file, workspaces_root, model_env)?
            }
            (PrivilegeStrategy::DropUidGid { uid, .. }, Some(home)) => {
                read_model_env(home, *uid, credential_keys)?;
                self.write_lane_private_file(file, workspaces_root, privilege)?
            }
            _ => self.write_lane_private_file(file, workspaces_root, privilege)?,
        };
        Ok((path, home))
    }
    fn grant_lane_code_access(&self, user: &str, code_dirs: &[&Path]) -> ForemandResult<()> {
        self.grants.grant(user, code_dirs)
    }

    fn provision_workspace_for_privilege(
        &self,
        ws: &Path,
        root: &Path,
        git: Option<RestrictedGitCheckout<'_>>,
        privilege: &PrivilegeStrategy,
    ) -> ForemandResult<bool> {
        let PrivilegeStrategy::SudoOnce { target_user, .. } = privilege else {
            return Ok(false);
        };
        validate_restricted_target_user(target_user)?;
        let (account_root, workspace) = restricted_workspace_path(ws, root)?;
        let uid = self.lookup_uid_gid(target_user)?.map(|(uid, _)| uid);
        verify_account_root_isolated(&account_root, target_user, uid)?;
        let mut op = vec![
            "provision",
            clean_abs_utf8(&account_root)?,
            clean_abs_utf8(&workspace)?,
        ];
        let out = if let Some(git) = git {
            let publish_timeout = OsCommandRunner::PROVISION_TIMEOUT - Duration::from_secs(5);
            let deadline = format!(
                "--deadline-ms={}",
                monotonic_ms()? + publish_timeout.as_millis()
            );
            op.extend([
                &deadline,
                clean_abs_utf8(git.base_tree)?,
                clean_abs_utf8(git.mirror_path)?,
                git.origin_url,
                git.base_sha,
            ]);
            if let Some(helper) = &self.provision_helper {
                op.push(validate_helper_path(helper)?);
            }
            self.runner
                .run_with_timeout(
                    SUDO_BIN_PATH,
                    &workspace_argv(target_user, &op)?,
                    OsCommandRunner::PROVISION_TIMEOUT,
                )
                .map_err(|err| workspace_op_error("provision", err))?
        } else {
            self.run_workspace_op(target_user, &op)?
        };
        if !out.success {
            let err = workspace_op_failure("provision", &out.stderr);
            return Err(if out.exit_code == Some(WORKSPACE_OP_ALREADY_EXISTS) {
                ForemandError::WorkspaceEntryExists(Box::new(err))
            } else {
                err
            });
        }
        Ok(true)
    }

    fn prepare_restricted_resume(
        &self,
        ws: &Path,
        root: &Path,
        (account, user): (LaneAccount, &str),
        mode: WorkspaceProvisioningMode,
    ) -> ForemandResult<()> {
        let (root, rel) = resolve_workspace_rel(ws, root).ok_or_else(|| {
            ws_err(format!(
                "workspace {} is outside workspaces_root",
                ws.display()
            ))
        })?;
        let account_root = WorkspaceReclaimManager::restricted_account_root(&root, rel, account)?;
        let uid = self.lookup_uid_gid(user)?.map(|(uid, _)| uid);
        verify_account_root_isolated(&account_root, user, uid)?;
        let mode = match mode {
            WorkspaceProvisioningMode::GitCow => ResumeMode::Existing,
            WorkspaceProvisioningMode::EmptyDirForTests => ResumeMode::Create,
        };
        self.resume_as_lane(user, &account_root, &root.join(rel), mode)
    }

    fn prepare_workspace_access(
        &self,
        ws: &Path,
        root: &Path,
        privilege: &PrivilegeStrategy,
    ) -> ForemandResult<()> {
        match privilege {
            PrivilegeStrategy::CurrentUser => verify_pinned_workspace_and_git(ws, root)
                .map_err(|e| ws_err(format!("workspace verification failed: {e}"))),
            PrivilegeStrategy::SudoOnce { target_user, .. } => {
                let (account, workspace) = restricted_workspace_path(ws, root)?;
                self.resume_as_lane(target_user, &account, &workspace, ResumeMode::Existing)
            }
            PrivilegeStrategy::DropUidGid { uid, gid, .. } => {
                ensure_intermediate_dirs_traversable(ws, root);
                if let Some((canon_root, rel)) = resolve_workspace_rel(ws, root)
                    && let Some(Component::Normal(acc)) = rel.components().next()
                {
                    let acc_dir = canon_root.join(acc);
                    if let Ok(fd) = open_partition(&acc_dir) {
                        unistd::fchown(&fd, Some(Uid::from_raw(*uid)), Some(Gid::from_raw(*gid)))
                            .map_err(|e| errno_err("fchown", &acc_dir, e))?;
                        stat::fchmod(&fd, Mode::S_IRWXU)
                            .map_err(|e| errno_err("fchmod", &acc_dir, e))?;
                    }
                }
                verify_ancestors_traversable(ws, *uid, *gid)?;
                verify_pinned_workspace_and_git(ws, root)
                    .map_err(|e| ws_err(format!("workspace verification failed: {e}")))?;
                chown_tree_pinned(ws, root, *uid, *gid)
            }
        }
    }

    fn write_lane_private_file(
        &self,
        (dir, filename, contents): (&Path, &str, &[u8]),
        workspaces_root: &Path,
        privilege: &PrivilegeStrategy,
    ) -> ForemandResult<PathBuf> {
        match privilege {
            PrivilegeStrategy::SudoOnce { target_user, .. } => self.write_private_as_lane(
                target_user,
                (dir, filename, contents),
                workspaces_root,
                None,
            ),
            _ => write_local_private_file(dir, filename, contents, workspaces_root, privilege),
        }
    }
}

fn workspace_op_summary(step: &str) -> String {
    format!(
        "workspace-op {step} (sudo -- /usr/bin/env foremand workspace-op {step} [arguments redacted])"
    )
}

fn workspace_op_error(step: &str, err: ForemandError) -> ForemandError {
    let summary = workspace_op_summary(step);
    match err {
        ForemandError::Io(err) => io::Error::new(err.kind(), format!("{summary}: {err}")).into(),
        err => ws_err(format!("{summary}: {err}")),
    }
}

fn workspace_op_failure(step: &str, stderr: &str) -> ForemandError {
    let detail = stderr
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix("foremand: "))
        .unwrap_or("command exited unsuccessfully");
    ws_err(format!("{}: {detail}", workspace_op_summary(step)))
}

fn restricted_workspace_path(ws: &Path, root: &Path) -> ForemandResult<(PathBuf, PathBuf)> {
    let (root, rel) = resolve_workspace_rel(ws, root).ok_or_else(|| {
        ws_err(format!(
            "workspace {} is outside workspaces_root {}",
            ws.display(),
            root.display()
        ))
    })?;
    let account = rel.iter().next().ok_or_else(|| ws_err("missing account"))?;
    let workspace = root.join(rel);
    let account = root.join(account);
    workspace_relative(&account, &workspace)?;
    Ok((account, workspace))
}

fn workspace_relative<'a>(account: &Path, ws: &'a Path) -> ForemandResult<&'a Path> {
    let relative = account_relative(account, ws)?;
    if relative.iter().next().is_some_and(|name| {
        name.as_bytes()
            .eq_ignore_ascii_case(STAGE_DIR_NAME.as_bytes())
    }) {
        return Err(ws_err("refusing workspace in the stage directory"));
    }
    Ok(relative)
}

fn pin_account(account: &Path) -> ForemandResult<OwnedFd> {
    let fd = open_partition(account).map_err(|e| io_path(account, e))?;
    let meta = stat::fstat(&fd).map_err(|e| errno_err("fstat", account, e))?;
    if meta.st_uid != unistd::geteuid().as_raw() || meta.st_mode & 0o077 != 0 {
        return Err(ws_err(format!(
            "account root {} must be private and lane-owned",
            account.display()
        )));
    }
    require_access(&fd, account, AccessFlags::X_OK)?;
    Ok(fd)
}

fn require_access(fd: &OwnedFd, path: &Path, flags: AccessFlags) -> ForemandResult<()> {
    unistd::faccessat(fd, c".", flags, AtFlags::AT_EACCESS).map_err(|e| io_path(path, e.into()))
}

#[derive(Clone, Copy)]
pub(super) enum ResumeMode {
    Existing,
    Create,
}

impl ResumeMode {
    pub(super) fn parse(mode: &str) -> ForemandResult<Self> {
        match mode {
            "existing" => Ok(Self::Existing),
            "create" => Ok(Self::Create),
            _ => Err(ws_err("invalid workspace resume mode")),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Existing => "existing",
            Self::Create => "create",
        }
    }
}

fn walk_workspace(mut fd: OwnedFd, relative: &Path, mode: ResumeMode) -> nix::Result<OwnedFd> {
    for name in relative.iter() {
        fd = match (open_child_dir(&fd, name), mode) {
            (Err(Errno::ENOENT), ResumeMode::Create) => {
                match stat::mkdirat(&fd, name, Mode::S_IRWXU) {
                    Ok(()) | Err(Errno::EEXIST) => {}
                    Err(err) => return Err(err),
                }
                open_child_dir(&fd, name)?
            }
            (other, _) => other?,
        };
    }
    Ok(fd)
}

pub(super) fn resume_workspace(
    account: &Path,
    ws: &Path,
    mode: ResumeMode,
) -> ForemandResult<bool> {
    let relative = workspace_relative(account, ws)?;
    let fd = match walk_workspace(pin_account(account)?, relative, mode) {
        Ok(fd) => fd,
        Err(Errno::ENOENT) if matches!(mode, ResumeMode::Existing) => return Ok(false),
        Err(e) => return Err(io_path(ws, e.into())),
    };
    require_access(&fd, ws, AccessFlags::W_OK)?;
    match open_child_dir(&fd, OsStr::new(".git")) {
        Ok(git) => require_access(&git, &ws.join(".git"), AccessFlags::W_OK)?,
        Err(Errno::ENOENT) => {}
        Err(e) => return Err(io_path(&ws.join(".git"), e.into())),
    }
    Ok(true)
}

fn provision_access_error(err: ForemandError) -> ForemandError {
    match &err {
        ForemandError::IoPath { source, .. }
        | ForemandError::Git(GitError::IoPath { source, .. })
            if source.kind() == io::ErrorKind::PermissionDenied =>
        {
            ws_err(format!(
                "{err}. Keep mirrors_root, bases_root and workspaces_root where the lane user can traverse to them"
            ))
        }
        _ => err,
    }
}

pub(super) fn provision_as_lane(
    account: &Path,
    ws: &Path,
    checkout: Option<CheckoutRequest<'_>>,
) -> ForemandResult<()> {
    let relative = workspace_relative(account, ws)?;
    let account_fd = pin_account(account).map_err(provision_access_error)?;
    if let Some(CheckoutRequest { git, .. }) = &checkout {
        validate_commit_sha(git.base_sha)
            .map_err(|e| ws_err(format!("invalid checkout base: {e}")))?;
        for path in [git.base_tree, git.mirror_path] {
            let code = open_pinned_dir(path).map_err(|err| provision_access_error(err.into()))?;
            require_access(&code, path, AccessFlags::R_OK | AccessFlags::X_OK)
                .map_err(provision_access_error)?;
        }
    }
    let (parent, name) = relative
        .parent()
        .zip(relative.file_name())
        .ok_or_else(|| ws_err("missing workspace parent or name"))?;
    let parent_fd = walk_workspace(
        account_fd.try_clone().map_err(|e| io_path(account, e))?,
        parent,
        ResumeMode::Create,
    )
    .map_err(|e| io_path(&account.join(parent), e.into()))?;
    match stat::fstatat(&parent_fd, name, AtFlags::AT_SYMLINK_NOFOLLOW) {
        Err(Errno::ENOENT) => {}
        Ok(_) => {
            let err = ws_err(format!("workspace {} already exists", ws.display()));
            return Err(ForemandError::WorkspaceEntryExists(Box::new(err)));
        }
        Err(e) => return Err(io_path(ws, e.into())),
    }
    let Some(checkout) = checkout else {
        return stat::mkdirat(&parent_fd, name, Mode::S_IRWXU).map_err(|e| {
            let err = io_path(ws, e.into());
            if e == Errno::EEXIST {
                ForemandError::WorkspaceEntryExists(Box::new(err))
            } else {
                err
            }
        });
    };
    provision_checkout(account, account_fd, (&parent_fd, name, ws), checkout)
}
