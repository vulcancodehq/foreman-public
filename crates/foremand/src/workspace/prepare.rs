use std::ffi::OsStr;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use foreman_git::path_guard::{open_partition, remove_entry_in_dir_fd};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{ForemandError, ForemandResult};

use super::checkout::{CheckoutRequest, RestrictedGitCheckout};
use super::lane_exec::CredentialMode;
use super::lane_ops::{ModelEnv, stage_sources, write_private};
use super::paths::{clean_abs_utf8, ws_err};
use super::provisioner::{ResumeMode, provision_as_lane, resume_workspace};
use super::runner::read_bounded;
use super::staging::{STAGE_DIR_NAME, stage_directory};

const MAX_REQUEST_BYTES: usize = 4 * 1024 * 1024;
const MAX_BATCH_WORKERS: usize = 16;
const BATCH_OPEN_FILES: libc::rlim_t = 4096;

/// The private files a lane needs before its process starts.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct LaneFilesRequest {
    /// Paths to try in order until one is unused. Empty when the lane needs no private tmpdir.
    pub tmpdirs: Vec<PathBuf>,
    pub launcher: Option<LauncherRequest>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct LauncherRequest {
    pub filename: String,
    pub contents: String,
    /// Keys of the lane account's model credential file to check.
    pub credential_keys: Vec<String>,
    #[serde(default)]
    pub credential_mode: CredentialMode,
}

impl LauncherRequest {
    pub(super) fn keys(&self) -> Vec<&str> {
        self.credential_keys.iter().map(String::as_str).collect()
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct CheckoutSpec {
    pub(super) base_tree: PathBuf,
    pub(super) mirror_path: PathBuf,
    pub(super) origin_url: String,
    pub(super) base_sha: String,
    #[serde(default)]
    pub(super) snapshot_digest: Option<String>,
    pub(super) helper: Option<PathBuf>,
    pub(super) deadline_ms: Option<u64>,
}

impl CheckoutSpec {
    fn request(&self) -> ForemandResult<CheckoutRequest<'_>> {
        clean_abs_utf8(&self.base_tree)?;
        clean_abs_utf8(&self.mirror_path)?;
        Ok(CheckoutRequest {
            git: RestrictedGitCheckout {
                base_tree: &self.base_tree,
                mirror_path: &self.mirror_path,
                origin_url: &self.origin_url,
                base_sha: &self.base_sha,
            },
            snapshot_digest: self.snapshot_digest.as_deref(),
            helper: self.helper.as_deref(),
            deadline_ms: self.deadline_ms.map(u128::from),
        })
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct LaunchSpec {
    pub(super) workspace: PathBuf,
    pub(super) checkout: Option<CheckoutSpec>,
    pub(super) files: LaneFilesRequest,
    pub(super) lane_home: Option<PathBuf>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct ResumeSpec {
    pub(super) workspace: PathBuf,
    pub(super) mode: ResumeMode,
    pub(super) files: LaneFilesRequest,
    pub(super) lane_home: Option<PathBuf>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct BatchEntry<T> {
    pub(super) id: Uuid,
    pub(super) lane: T,
}

/// How long each stage of one checkout took.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckoutTimings {
    pub clone: Duration,
    pub mode_restore: Duration,
    /// Setting up the Git directory, from the snapshot or by a fetch, and publishing the checkout.
    pub git_setup: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrepareStage {
    Workspace,
    LaneFiles,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum PrepareErrorKind {
    AlreadyExists,
    Other,
    CleanupFailed,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct PrepareError {
    pub(super) stage: PrepareStage,
    pub(super) kind: PrepareErrorKind,
    pub(super) message: String,
}

impl PrepareError {
    fn new(stage: PrepareStage, err: &ForemandError) -> Self {
        Self {
            stage,
            kind: match err {
                ForemandError::WorkspaceEntryExists(_) => PrepareErrorKind::AlreadyExists,
                _ => PrepareErrorKind::Other,
            },
            message: err.to_string(),
        }
    }

    fn after_discarding(mut self, account: &Path, created: &Path) -> Self {
        if let Err(err) = discard(account, created) {
            self.kind = PrepareErrorKind::CleanupFailed;
            self.message = format!("{}. Cleanup failed: {err}", self.message);
        }
        self
    }

    pub(super) fn into_error(self) -> ForemandError {
        let err = ws_err(self.message);
        match self.kind {
            PrepareErrorKind::AlreadyExists => ForemandError::WorkspaceEntryExists(Box::new(err)),
            PrepareErrorKind::Other | PrepareErrorKind::CleanupFailed => err,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(super) enum PrepareReply {
    Ready {
        tmpdir: Option<PathBuf>,
        launcher_path: Option<PathBuf>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        checkout: Option<CheckoutTimings>,
    },
    Missing,
    Failed(PrepareError),
}

pub(super) fn read_request<T: DeserializeOwned>(input: impl Read) -> ForemandResult<T> {
    let bytes = read_bounded(input, MAX_REQUEST_BYTES)?;
    serde_json::from_slice(&bytes).map_err(|_| ws_err("invalid lane preparation request"))
}

pub(super) fn prepare_launch(account: &Path, spec: &LaunchSpec) -> PrepareReply {
    let workspace = spec
        .checkout
        .as_ref()
        .map(CheckoutSpec::request)
        .transpose()
        .and_then(|checkout| provision_as_lane(account, &spec.workspace, checkout));
    let checkout = match workspace {
        Ok(checkout) => checkout,
        Err(err) => {
            return PrepareReply::Failed(PrepareError::new(PrepareStage::Workspace, &err));
        }
    };
    create_lane_files(account, &spec.files, spec.lane_home.as_deref(), checkout)
        .unwrap_or_else(|err| PrepareReply::Failed(err.after_discarding(account, &spec.workspace)))
}

pub(super) fn prepare_resume(account: &Path, spec: &ResumeSpec) -> PrepareReply {
    match resume_workspace(account, &spec.workspace, spec.mode) {
        Ok(true) => create_lane_files(account, &spec.files, spec.lane_home.as_deref(), None)
            .unwrap_or_else(PrepareReply::Failed),
        Ok(false) => PrepareReply::Missing,
        Err(err) => PrepareReply::Failed(PrepareError::new(PrepareStage::Workspace, &err)),
    }
}

pub(super) fn prepare_batch(
    account: &Path,
    batch: &[BatchEntry<LaunchSpec>],
) -> Vec<BatchEntry<PrepareReply>> {
    raise_open_file_limit();
    let next = AtomicUsize::new(0);
    let replies: Vec<OnceLock<PrepareReply>> = batch.iter().map(|_| OnceLock::new()).collect();
    let work = || {
        while let Some((entry, reply)) = {
            let index = next.fetch_add(1, Ordering::Relaxed);
            batch.get(index).zip(replies.get(index))
        } {
            let _ = reply.set(prepare_launch(account, &entry.lane));
        }
    };
    thread::scope(|scope| {
        let workers: Vec<_> = (0..batch.len().min(MAX_BATCH_WORKERS))
            .map(|_| scope.spawn(work))
            .collect();
        for worker in workers {
            let _ = worker.join();
        }
    });
    batch
        .iter()
        .zip(replies)
        .filter_map(|(entry, reply)| {
            let lane = reply.into_inner()?;
            Some(BatchEntry { id: entry.id, lane })
        })
        .collect()
}

// launchd gives the daemon, and so this process, a soft limit of 256 open files.
fn raise_open_file_limit() {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: Both calls only access `limit`, which outlives them.
    unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) == 0 {
            limit.rlim_cur = limit.rlim_cur.max(limit.rlim_max.min(BATCH_OPEN_FILES));
            libc::setrlimit(libc::RLIMIT_NOFILE, &raw const limit);
        }
    }
}

fn create_lane_files(
    account: &Path,
    files: &LaneFilesRequest,
    lane_home: Option<&Path>,
    checkout: Option<CheckoutTimings>,
) -> Result<PrepareReply, PrepareError> {
    let failed = |err: ForemandError| PrepareError::new(PrepareStage::LaneFiles, &err);
    let tmpdir = create_tmpdir(account, &files.tmpdirs).map_err(failed)?;
    let launcher_path = match (tmpdir, &files.launcher) {
        (_, None) => None,
        (None, Some(_)) => return Err(failed(ws_err("launcher file needs a private tmpdir"))),
        (Some(tmpdir), Some(launcher)) => {
            let keys = launcher.keys();
            let model_env = lane_home.map(|home| ModelEnv {
                home,
                mode: launcher.credential_mode,
                keys: &keys,
            });
            let file = (launcher.filename.as_str(), launcher.contents.as_bytes());
            write_private(account, tmpdir, file, model_env)
                .map_err(|err| failed(err).after_discarding(account, tmpdir))?;
            Some(tmpdir.join(&launcher.filename))
        }
    };
    Ok(PrepareReply::Ready {
        tmpdir: tmpdir.map(Path::to_path_buf),
        launcher_path,
        checkout,
    })
}

fn create_tmpdir<'a>(
    account: &Path,
    candidates: &'a [PathBuf],
) -> ForemandResult<Option<&'a Path>> {
    let mut occupied = None;
    for path in candidates {
        match provision_as_lane(account, path, None) {
            Ok(_) => return Ok(Some(path)),
            Err(err @ ForemandError::WorkspaceEntryExists(_)) => occupied = Some(err),
            Err(err) => return Err(err),
        }
    }
    occupied.map_or(Ok(None), Err)
}

fn discard(account: &Path, path: &Path) -> ForemandResult<()> {
    let root = open_partition(account)?;
    let name = format!("rollback-{}", Uuid::new_v4().simple());
    if stage_sources(&root, account, path, &name, &[])? {
        let stage = stage_directory(&root, false)?;
        let _ = remove_entry_in_dir_fd(stage, &account.join(STAGE_DIR_NAME), OsStr::new(&name));
    }
    Ok(())
}
