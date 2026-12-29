use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use foreman_git::path_guard::{open_child_dir, open_partition, open_pinned_dir};
use foreman_git::{GitError, GitSnapshot, refresh_git_snapshot, validate_commit_sha};
use foreman_protocol::LaneAccount;
use foreman_runtime::{PrivilegeStrategy, SUDO_BIN_PATH};
use nix::errno::Errno;
use nix::fcntl::AtFlags;
use nix::sys::stat::{self, Mode};
use nix::unistd::{self, AccessFlags, Gid, Uid};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::config::{LaneIdentityPolicy, WorkspaceProvisioningMode};
use crate::error::{ForemandError, ForemandResult};
use crate::harness::resolve_lane_home;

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
    account_relative, clean_abs_utf8, create_err, errno_err, io_path,
    resolve_restricted_user_uid_gid, resolve_workspace_rel, validate_restricted_target_user,
    ws_err,
};
use super::prepare::{
    BatchEntry, CheckoutSpec, CheckoutTimings, LaneFilesRequest, LaunchSpec, LauncherRequest,
    PrepareError, PrepareErrorKind, PrepareReply, PrepareStage, ResumeSpec,
};
use super::private_files::{validate_safe_lane_filename, write_local_private_file};
use super::reclaim::WorkspaceReclaimManager;
use super::runner::{CommandOutput, CommandRunner, OsCommandRunner, workspace_argv};
use super::staging::STAGE_DIR_NAME;

/// A new restricted lane, with the workspace and private files to create for it.
pub struct RestrictedLaunch {
    pub id: Uuid,
    pub workspace: PathBuf,
    pub files: LaneFilesRequest,
}

/// A restricted lane to start again in its workspace, with the private files to create for it.
pub struct RestrictedResume {
    pub account: LaneAccount,
    pub workspace: PathBuf,
    pub mode: WorkspaceProvisioningMode,
    pub files: LaneFilesRequest,
}

/// The private files created for a lane.
#[derive(Debug, Default)]
pub struct LaneFiles {
    pub tmpdir: Option<PathBuf>,
    /// The launcher file, and the account home whose credentials the lane reads when it starts.
    pub launcher: Option<(PathBuf, Option<PathBuf>)>,
    pub stages: ProvisionStages,
}

/// How long the stages of preparing a lane's checkout took. A cache state is `None` when the
/// stage did not run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProvisionStages {
    pub git_refresh: Duration,
    pub snapshot_cache_hit: Option<bool>,
    pub acl_repair: Duration,
    pub acl_cache_hit: Option<bool>,
    pub checkout: CheckoutTimings,
}

impl ProvisionStages {
    /// Combines two lanes: the slowest time of each stage, and a hit only if both were hits.
    pub(crate) fn slowest(self, other: Self) -> Self {
        let both = |a: Option<bool>, b: Option<bool>| match (a, b) {
            (Some(a), Some(b)) => Some(a && b),
            (a, b) => a.or(b),
        };
        let (a, b) = (self.checkout, other.checkout);
        Self {
            git_refresh: self.git_refresh.max(other.git_refresh),
            snapshot_cache_hit: both(self.snapshot_cache_hit, other.snapshot_cache_hit),
            acl_repair: self.acl_repair.max(other.acl_repair),
            acl_cache_hit: both(self.acl_cache_hit, other.acl_cache_hit),
            checkout: CheckoutTimings {
                clone: a.clone.max(b.clone),
                mode_restore: a.mode_restore.max(b.mode_restore),
                git_setup: a.git_setup.max(b.git_setup),
            },
        }
    }
}

#[derive(Debug)]
pub struct PrepareFailure {
    pub stage: PrepareStage,
    /// The lane command may have left a workspace or a tmpdir behind.
    pub may_leave_files: bool,
    pub error: ForemandError,
}

impl PrepareFailure {
    pub fn unknown_outcome(error: ForemandError) -> Self {
        Self {
            may_leave_files: true,
            ..Self::from(error)
        }
    }
}

impl From<ForemandError> for PrepareFailure {
    fn from(error: ForemandError) -> Self {
        Self {
            stage: PrepareStage::Workspace,
            may_leave_files: false,
            error,
        }
    }
}

/// Strategy ensuring a lane workspace is created/owned, traversable, and writable by the lane user.
pub trait WorkspaceAccessPreparer: Send + Sync {
    /// Writes `launcher` into `dir` and checks, as the lane, the credentials it requests from the
    /// lane account's own model credential file. Returns the launcher
    /// path and the account home whose file the lane reads again when it starts. A lane that runs
    /// as the current user has no separate account, so it gets no home.
    fn write_launcher_file(
        &self,
        dir: &Path,
        launcher: &LauncherRequest,
        workspaces_root: &Path,
        privilege: &PrivilegeStrategy,
    ) -> ForemandResult<(PathBuf, Option<PathBuf>)> {
        let file = (dir, &*launcher.filename, launcher.contents.as_bytes());
        self.write_lane_private_file(file, workspaces_root, privilege)
            .map(|path| (path, None))
    }
    /// Prepares restricted lanes of one account with one lane command, and returns one result per
    /// launch in the same order. `Err` means that the command never ran.
    fn prepare_restricted_launches(
        &self,
        _workspaces_root: &Path,
        _privilege: &PrivilegeStrategy,
        _git: Option<RestrictedGitCheckout<'_>>,
        _launches: &[RestrictedLaunch],
    ) -> ForemandResult<Vec<Result<LaneFiles, PrepareFailure>>> {
        Err(ws_err("restricted lane launch unavailable"))
    }
    /// Checks a restricted lane's workspace and creates its private files with one lane command.
    fn prepare_restricted_resume(
        &self,
        _workspaces_root: &Path,
        _privilege: &PrivilegeStrategy,
        _resume: &RestrictedResume,
    ) -> Result<LaneFiles, PrepareFailure> {
        Err(ws_err("restricted lane resume unavailable").into())
    }

    fn prepare_workspace_access(
        &self,
        ws: &Path,
        root: &Path,
        privilege: &PrivilegeStrategy,
    ) -> ForemandResult<()>;

    /// Lets `lane_user` read the repository code kept in each of `code_dirs` (the mirrors and
    /// base-tree directories), and traverse their founder-only parent roots. Returns whether every
    /// grant was already in place. Run on a blocking worker.
    fn grant_lane_code_access(
        &self,
        _lane_user: &str,
        _code_dirs: &[&Path],
    ) -> ForemandResult<bool> {
        Ok(true)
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

    fn verify_account_root(&self, account_root: &Path, user: &str) -> ForemandResult<()> {
        validate_restricted_target_user(user)?;
        let uid = self.lookup_uid_gid(user)?.map(|(uid, _)| uid);
        verify_account_root_isolated(account_root, user, uid)
    }

    fn checkout_spec(
        &self,
        git: RestrictedGitCheckout<'_>,
        snapshot_digest: Option<&str>,
    ) -> ForemandResult<CheckoutSpec> {
        clean_abs_utf8(git.base_tree)?;
        clean_abs_utf8(git.mirror_path)?;
        if let Some(helper) = &self.provision_helper {
            validate_helper_path(helper)?;
        }
        let publish_timeout = OsCommandRunner::PROVISION_TIMEOUT - Duration::from_secs(5);
        let deadline_ms = monotonic_ms()? + publish_timeout.as_millis();
        Ok(CheckoutSpec {
            base_tree: git.base_tree.to_path_buf(),
            mirror_path: git.mirror_path.to_path_buf(),
            origin_url: git.origin_url.to_owned(),
            base_sha: git.base_sha.to_owned(),
            snapshot_digest: snapshot_digest.map(str::to_owned),
            helper: self.provision_helper.clone(),
            deadline_ms: Some(u64::try_from(deadline_ms).map_err(io::Error::other)?),
        })
    }

    fn launch_spec(
        &self,
        launch: &RestrictedLaunch,
        workspaces_root: &Path,
        privilege: &PrivilegeStrategy,
        git: Option<(RestrictedGitCheckout<'_>, Option<&str>)>,
    ) -> ForemandResult<(PathBuf, LaunchSpec)> {
        let (account_root, workspace) =
            restricted_workspace_path(&launch.workspace, workspaces_root)?;
        let (files, lane_home) = self.lane_files_spec(&launch.files, &account_root, privilege)?;
        let spec = LaunchSpec {
            workspace,
            checkout: git
                .map(|(git, digest)| self.checkout_spec(git, digest))
                .transpose()?,
            files,
            lane_home,
        };
        Ok((account_root, spec))
    }

    fn lane_files_spec(
        &self,
        files: &LaneFilesRequest,
        account_root: &Path,
        privilege: &PrivilegeStrategy,
    ) -> ForemandResult<(LaneFilesRequest, Option<PathBuf>)> {
        let lane_home = match &files.launcher {
            Some(launcher) => {
                validate_safe_lane_filename(&launcher.filename)?;
                self.launcher_home(privilege)?
            }
            None => None,
        };
        let workspaces_root = account_root
            .parent()
            .ok_or_else(|| ws_err("missing workspaces root"))?;
        let tmpdirs = files
            .tmpdirs
            .iter()
            .map(
                |tmpdir| match restricted_workspace_path(tmpdir, workspaces_root)? {
                    (account, tmpdir) if account == account_root => Ok(tmpdir),
                    _ => Err(ws_err("lane tmpdir is outside the account root")),
                },
            )
            .collect::<ForemandResult<_>>()?;
        let files = LaneFilesRequest {
            tmpdirs,
            launcher: files.launcher.clone(),
        };
        Ok((files, lane_home))
    }

    fn run_prepare(
        &self,
        user: &str,
        (op, account_root): (&str, &Path),
        request: &impl Serialize,
        timeout: Option<Duration>,
    ) -> ForemandResult<ForemandResult<CommandOutput>> {
        let argv = workspace_argv(user, &[op, clean_abs_utf8(account_root)?])?;
        let request = serde_json::to_vec(request)?;
        let out = match timeout {
            Some(timeout) => {
                self.runner
                    .run_with_stdin_timeout(SUDO_BIN_PATH, &argv, &request, timeout)
            }
            None => self.runner.run_with_stdin(SUDO_BIN_PATH, &argv, &request),
        };
        Ok(out.map_err(|err| workspace_op_error(op, err)))
    }
}

// sudo can print lines of its own around the reply.
fn read_replies<T: DeserializeOwned>(op: &str, out: &CommandOutput) -> ForemandResult<Vec<T>> {
    let replies: Vec<T> = out
        .stdout
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    if replies.is_empty() {
        return Err(workspace_op_failure(op, &out.stderr));
    }
    Ok(replies)
}

fn resolve_reply(
    op: &str,
    replies: Vec<PrepareReply>,
    distrust: Option<&ForemandError>,
) -> ForemandResult<PrepareReply> {
    let count = replies.len();
    let refused = replies.iter().all(is_occupied_workspace);
    match (replies.into_iter().next(), distrust) {
        (Some(reply), _) if refused => Ok(reply),
        (_, Some(err)) => Err(repeat_error(err)),
        (Some(reply), None) if count == 1 => Ok(reply),
        _ => {
            let summary = workspace_op_summary(op);
            Err(ws_err(format!("{summary}: {count} replies for one lane")))
        }
    }
}

fn is_occupied_workspace(reply: &PrepareReply) -> bool {
    matches!(
        reply,
        PrepareReply::Failed(PrepareError {
            stage: PrepareStage::Workspace,
            kind: PrepareErrorKind::AlreadyExists,
            ..
        })
    )
}

fn read_single_reply(op: &str, out: &CommandOutput) -> ForemandResult<PrepareReply> {
    let replies = read_replies(op, out)?;
    let ready = replies
        .iter()
        .any(|reply| matches!(reply, PrepareReply::Ready { .. }));
    let distrust = (ready && !out.success).then(|| workspace_op_failure(op, &out.stderr));
    resolve_reply(op, replies, distrust.as_ref())
}

fn read_batch_replies(
    op: &str,
    out: &CommandOutput,
    lanes: &[BatchEntry<LaunchSpec>],
) -> ForemandResult<Vec<ForemandResult<PrepareReply>>> {
    let mut replies: HashMap<Uuid, Vec<PrepareReply>> =
        lanes.iter().map(|lane| (lane.id, Vec::new())).collect();
    let mut distrust = (!out.success).then(|| workspace_op_failure(op, &out.stderr));
    for BatchEntry { id, lane } in read_replies::<Vec<_>>(op, out)?.into_iter().flatten() {
        match replies.get_mut(&id) {
            Some(replies) => replies.push(lane),
            None => {
                let summary = workspace_op_summary(op);
                distrust.get_or_insert_with(|| {
                    ws_err(format!("{summary}: reply for unknown lane {id}"))
                });
            }
        }
    }
    let resolve = |lane: &BatchEntry<LaunchSpec>| {
        let replies = replies.remove(&lane.id).unwrap_or_default();
        resolve_reply(op, replies, distrust.as_ref())
    };
    Ok(lanes.iter().map(resolve).collect())
}

fn prepared_files(
    op: &str,
    reply: PrepareReply,
    requested: &LaneFilesRequest,
    lane_home: Option<PathBuf>,
) -> Result<LaneFiles, PrepareFailure> {
    let summary = workspace_op_summary(op);
    match reply {
        PrepareReply::Ready {
            tmpdir,
            launcher_path,
            checkout,
        } => {
            let launcher_matches = match (&tmpdir, &requested.launcher) {
                (Some(dir), Some(launcher)) => {
                    launcher_path.as_ref() == Some(&dir.join(&launcher.filename))
                }
                (None, Some(_)) => false,
                (_, None) => launcher_path.is_none(),
            };
            let tmpdir_matches = match &tmpdir {
                Some(tmpdir) => requested.tmpdirs.contains(tmpdir),
                None => requested.tmpdirs.is_empty(),
            };
            if !tmpdir_matches || !launcher_matches {
                let err = ws_err(format!("{summary}: unexpected paths in the reply"));
                return Err(PrepareFailure::unknown_outcome(err));
            }
            Ok(LaneFiles {
                tmpdir,
                launcher: launcher_path.map(|path| (path, lane_home)),
                stages: ProvisionStages {
                    checkout: checkout.unwrap_or_default(),
                    ..ProvisionStages::default()
                },
            })
        }
        PrepareReply::Missing => Err(PrepareFailure::unknown_outcome(ws_err(format!(
            "{summary}: workspace is missing"
        )))),
        PrepareReply::Failed(mut err) => {
            err.message = format!("{summary}: {}", err.message);
            Err(PrepareFailure {
                stage: err.stage,
                may_leave_files: err.kind == PrepareErrorKind::CleanupFailed,
                error: err.into_error(),
            })
        }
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
        dir: &Path,
        launcher: &LauncherRequest,
        workspaces_root: &Path,
        privilege: &PrivilegeStrategy,
    ) -> ForemandResult<(PathBuf, Option<PathBuf>)> {
        let file = (dir, &*launcher.filename, launcher.contents.as_bytes());
        let home = self.launcher_home(privilege)?;
        let path = match (privilege, &home) {
            (PrivilegeStrategy::DropUidGid { uid, .. }, Some(home)) => {
                read_model_env(home, *uid, launcher.credential_mode, &launcher.keys())?;
                self.write_lane_private_file(file, workspaces_root, privilege)?
            }
            _ => self.write_lane_private_file(file, workspaces_root, privilege)?,
        };
        Ok((path, home))
    }
    fn grant_lane_code_access(&self, user: &str, code_dirs: &[&Path]) -> ForemandResult<bool> {
        self.grants.grant(user, code_dirs)
    }

    fn prepare_restricted_launches(
        &self,
        root: &Path,
        privilege: &PrivilegeStrategy,
        git: Option<RestrictedGitCheckout<'_>>,
        launches: &[RestrictedLaunch],
    ) -> ForemandResult<Vec<Result<LaneFiles, PrepareFailure>>> {
        let PrivilegeStrategy::SudoOnce { target_user, .. } = privilege else {
            return Err(ws_err("lane account is not restricted"));
        };
        let refreshing = Instant::now();
        let snapshot = git.and_then(|git| {
            let runtime = tokio::runtime::Handle::try_current().ok()?;
            runtime.block_on(refresh_launch_snapshot(git))
        });
        let git_refresh = refreshing.elapsed();
        let digest = snapshot.as_ref().map(|snapshot| snapshot.digest.as_str());
        let checkout = git.map(|git| (git, digest));
        let mut lanes = Vec::with_capacity(launches.len());
        let mut account_root = None;
        for launch in launches {
            let (account, lane) = self.launch_spec(launch, root, privilege, checkout)?;
            if *account_root.get_or_insert_with(|| account.clone()) != account {
                return Err(ws_err("one batch cannot prepare lanes of two accounts"));
            }
            lanes.push(BatchEntry {
                id: launch.id,
                lane,
            });
        }
        let account_root = account_root.ok_or_else(|| ws_err("no lanes to prepare"))?;
        self.verify_account_root(&account_root, target_user)?;
        let timeout = git.map(|_| OsCommandRunner::PROVISION_TIMEOUT);
        let (op, out) = if let [only] = lanes.as_slice() {
            let target = ("prepare-launch", account_root.as_path());
            (
                target.0,
                self.run_prepare(target_user, target, &only.lane, timeout)?,
            )
        } else {
            let target = ("prepare-batch", account_root.as_path());
            (
                target.0,
                self.run_prepare(target_user, target, &lanes, timeout)?,
            )
        };
        let replies = out
            .and_then(|out| match lanes.as_slice() {
                [_] => Ok(vec![read_single_reply(op, &out)]),
                _ => read_batch_replies(op, &out, &lanes),
            })
            .unwrap_or_else(|err| lanes.iter().map(|_| Err(repeat_error(&err))).collect());
        Ok(lanes
            .into_iter()
            .zip(replies)
            .map(|(BatchEntry { lane, .. }, reply)| {
                let reply = reply.map_err(PrepareFailure::unknown_outcome)?;
                let mut files = prepared_files(op, reply, &lane.files, lane.lane_home)?;
                files.stages.git_refresh = git_refresh;
                files.stages.snapshot_cache_hit =
                    git.map(|_| snapshot.as_ref().is_some_and(|snapshot| snapshot.cache_hit));
                Ok(files)
            })
            .collect())
    }

    fn prepare_restricted_resume(
        &self,
        root: &Path,
        privilege: &PrivilegeStrategy,
        resume: &RestrictedResume,
    ) -> Result<LaneFiles, PrepareFailure> {
        const OP: &str = "prepare-resume";
        let PrivilegeStrategy::SudoOnce { target_user, .. } = privilege else {
            return Err(ws_err("lane account is not restricted").into());
        };
        let missing = |detail| ws_err(format!("workspace {} {detail}", resume.workspace.display()));
        let (root, rel) = resolve_workspace_rel(&resume.workspace, root)
            .ok_or_else(|| missing("is outside workspaces_root"))?;
        let account_root =
            WorkspaceReclaimManager::restricted_account_root(&root, rel, resume.account)?;
        self.verify_account_root(&account_root, target_user)?;
        let (files, lane_home) = self.lane_files_spec(&resume.files, &account_root, privilege)?;
        let spec = ResumeSpec {
            workspace: root.join(rel),
            mode: match resume.mode {
                WorkspaceProvisioningMode::GitCow => ResumeMode::Existing,
                WorkspaceProvisioningMode::EmptyDirForTests => ResumeMode::Create,
            },
            files,
            lane_home,
        };
        let reply = self
            .run_prepare(target_user, (OP, &account_root), &spec, None)?
            .and_then(|out| read_single_reply(OP, &out))
            .map_err(PrepareFailure::unknown_outcome)?;
        if matches!(reply, PrepareReply::Missing) {
            return Err(missing("no longer exists").into());
        }
        prepared_files(OP, reply, &spec.files, spec.lane_home)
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
            PrivilegeStrategy::SudoOnce { .. } => Err(ws_err(
                "only the lane account can prepare a restricted workspace",
            )),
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
}

/// Prepares the Git directory that restricted lanes copy, and returns it once it matches the
/// mirror. Without one each lane fetches from the mirror.
pub(crate) async fn refresh_launch_snapshot(git: RestrictedGitCheckout<'_>) -> Option<GitSnapshot> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    refresh_git_snapshot(git.base_tree, git.mirror_path, git.base_sha)
        .await
        .inspect_err(|error| {
            tracing::warn!(%error, base_sha = git.base_sha, "lanes will fetch from the mirror");
        })
        .ok()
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

pub(crate) fn repeat_error(err: &ForemandError) -> ForemandError {
    match err {
        ForemandError::Io(err) => io::Error::new(err.kind(), err.to_string()).into(),
        ForemandError::WorkspaceProvision { reason } => ws_err(reason.clone()),
        err => ws_err(err.to_string()),
    }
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

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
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
) -> ForemandResult<Option<CheckoutTimings>> {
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
        stat::mkdirat(&parent_fd, name, Mode::S_IRWXU).map_err(|e| create_err(ws, e))?;
        return Ok(None);
    };
    provision_checkout(account, account_fd, (&parent_fd, name, ws), checkout).map(Some)
}
