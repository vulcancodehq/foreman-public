//! The private lane log directory: trusted opens, tail repair and retention.

use std::fs::File;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use foreman_ipc::privilege::has_extended_acl;
use foreman_ipc::{current_euid, ensure_private_dir, read_dir_names_at};
use foreman_protocol::observability::lane_log_file_name;
use foreman_store::LaneLogUse;
use nix::errno::Errno;
use nix::fcntl::{AtFlags, OFlag, openat};
use nix::sys::stat::{FileStat, Mode, SFlag, fstat, fstatat};
use nix::unistd::{UnlinkatFlags, unlinkat};
use tracing::warn;
use uuid::Uuid;

use super::LaneLifecycle;
use crate::error::{ForemandError, ForemandResult};

const DAY_MS: i64 = 86_400_000;
const LOG_TTL_MS: i64 = 14 * DAY_MS;
const LOG_DIR_TARGET_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const GENERATION_TTL_MS: i64 = 90 * DAY_MS;
const PRUNE_BATCH: u32 = 1000;
const REPAIR_BLOCK_BYTES: u64 = 64 * 1024;

/// A stored log that retention can remove.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredLaneLog {
    pub attempt_id: Uuid,
    pub size: u64,
    pub modified_ms: i64,
}

/// Storage of the lane logs, by file name.
pub trait LaneLogFiles: Send + Sync {
    /// Opens a log for appending, creating it if it does not exist.
    fn open(&self, name: &str) -> io::Result<Box<dyn LaneLogFile>>;
    fn list(&self) -> io::Result<Vec<StoredLaneLog>>;
    /// Removes a log. A missing log counts as removed.
    fn remove(&self, name: &str) -> io::Result<()>;
}

/// An open log that ends with a complete record.
pub trait LaneLogFile: Send {
    fn size(&self) -> u64;
    /// Appends one record. After an error the log may end with a part of it.
    fn append(&mut self, record: &[u8]) -> io::Result<()>;
    /// Cuts the log back to `size`, the end of an earlier record.
    fn truncate(&mut self, size: u64) -> io::Result<()>;
}

/// [`LaneLogFiles`] in a `0700` directory that stays open.
pub struct LaneLogDir {
    path: PathBuf,
    dir: Mutex<Option<Arc<OwnedFd>>>,
}

impl LaneLogDir {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            dir: Mutex::default(),
        }
    }

    fn dir(&self) -> io::Result<Arc<OwnedFd>> {
        let mut dir = self.dir.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(open) = &*dir {
            return Ok(Arc::clone(open));
        }
        if let Some(parent) = self.path.parent()
            && !parent.exists()
        {
            ensure_private_dir(parent).map_err(io::Error::other)?;
        }
        let open = Arc::new(ensure_private_dir(&self.path).map_err(io::Error::other)?);
        *dir = Some(Arc::clone(&open));
        Ok(open)
    }

    fn open_in(dir: &OwnedFd, name: &str) -> io::Result<Box<dyn LaneLogFile>> {
        let flags = OFlag::O_CREAT
            | OFlag::O_RDWR
            | OFlag::O_NOFOLLOW
            | OFlag::O_NONBLOCK
            | OFlag::O_CLOEXEC;
        let mode = Mode::S_IRUSR | Mode::S_IWUSR;
        let file = File::from(openat(dir, name, flags, mode)?);
        let stat = fstat(&file)?;
        if !is_private_file(&stat) || has_extended_acl(&file)? {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("{name} is not a private regular file with a single link"),
            ));
        }
        let size = u64::try_from(stat.st_size).unwrap_or(0);
        let complete = complete_len(&file, size)?;
        if complete < size {
            file.set_len(complete)?;
        }
        Ok(Box::new(OpenLog {
            file,
            size: complete,
        }))
    }
}

impl LaneLogFiles for LaneLogDir {
    fn open(&self, name: &str) -> io::Result<Box<dyn LaneLogFile>> {
        match Self::open_in(self.dir()?.as_ref(), name) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                *self.dir.lock().unwrap_or_else(PoisonError::into_inner) = None;
                Self::open_in(self.dir()?.as_ref(), name)
            }
            opened => opened,
        }
    }

    fn list(&self) -> io::Result<Vec<StoredLaneLog>> {
        let dir = self.dir()?;
        let names = read_dir_names_at(&dir, &self.path).map_err(io::Error::other)?;
        let mut logs = Vec::with_capacity(names.len());
        for name in names {
            let Some(attempt_id) = name
                .strip_suffix(".jsonl")
                .and_then(|id| Uuid::try_parse(id).ok())
                .filter(|&id| lane_log_file_name(id) == name)
            else {
                continue;
            };
            let stat = match fstatat(dir.as_ref(), name.as_str(), AtFlags::AT_SYMLINK_NOFOLLOW) {
                Ok(stat) => stat,
                Err(Errno::ENOENT) => continue,
                Err(err) => return Err(err.into()),
            };
            logs.push(StoredLaneLog {
                attempt_id,
                size: u64::try_from(stat.st_size).unwrap_or(0),
                modified_ms: stat.st_mtime.saturating_mul(1000),
            });
        }
        Ok(logs)
    }

    fn remove(&self, name: &str) -> io::Result<()> {
        match unlinkat(self.dir()?.as_ref(), name, UnlinkatFlags::NoRemoveDir) {
            Ok(()) | Err(Errno::ENOENT) => Ok(()),
            Err(err) => Err(err.into()),
        }
    }
}

fn is_private_file(stat: &FileStat) -> bool {
    let kind = SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT;
    let mode = Mode::from_bits_truncate(stat.st_mode);
    kind == SFlag::S_IFREG
        && mode == Mode::S_IRUSR | Mode::S_IWUSR
        && stat.st_nlink == 1
        && stat.st_uid == current_euid()
}

/// Length up to and including the last newline.
fn complete_len(file: &File, size: u64) -> io::Result<u64> {
    let mut end = size;
    let mut block = Vec::new();
    while end > 0 {
        let start = end.saturating_sub(REPAIR_BLOCK_BYTES);
        block.resize((end - start) as usize, 0);
        file.read_exact_at(&mut block, start)?;
        if let Some(at) = block.iter().rposition(|&b| b == b'\n') {
            return Ok(start + at as u64 + 1);
        }
        end = start;
    }
    Ok(0)
}

struct OpenLog {
    file: File,
    size: u64,
}

impl LaneLogFile for OpenLog {
    fn size(&self) -> u64 {
        self.size
    }

    fn append(&mut self, record: &[u8]) -> io::Result<()> {
        if let Err(error) = self.file.write_all_at(record, self.size) {
            let _ = self.file.set_len(self.size);
            return Err(error);
        }
        self.size += record.len() as u64;
        Ok(())
    }

    fn truncate(&mut self, size: u64) -> io::Result<()> {
        if size < self.size {
            self.file.set_len(size)?;
            self.size = size;
        }
        Ok(())
    }
}

/// A log that nothing wrote to when it was listed.
struct CompletedLog {
    completed_ms: i64,
    /// `None` for a log without a lane.
    seen: Option<LaneLogUse>,
    log: StoredLaneLog,
}

impl LaneLifecycle {
    /// Applies log and telemetry retention. Skips every attempt whose output is still in use.
    /// Neither depends on the other, so a failure of one leaves the other in effect.
    pub(crate) async fn prune_lane_observability(&self) -> ForemandResult<()> {
        let now_ms = self.now_ms();
        let swept = self.sweep_lane_logs(now_ms).await;
        let pruned = self
            .core
            .store
            .prune_lane_generations(now_ms - GENERATION_TTL_MS, PRUNE_BATCH)
            .await;
        if let (Err(_), Err(error)) = (&swept, &pruned) {
            warn!(%error, "failed to prune lane generations");
        }
        swept?;
        pruned?;
        Ok(())
    }

    async fn sweep_lane_logs(&self, now_ms: i64) -> ForemandResult<()> {
        let logs = blocking_io(self.lane_logs.list()).await?;
        let mut total: u64 = logs.iter().map(|log| log.size).sum();
        let mut completed = self.completed_logs(logs).await?;
        completed.sort_unstable_by_key(|entry| (entry.completed_ms, entry.log.attempt_id));
        for CompletedLog {
            completed_ms,
            seen,
            log,
        } in completed
        {
            let expired = completed_ms.saturating_add(LOG_TTL_MS) <= now_ms;
            if !expired && total <= LOG_DIR_TARGET_BYTES {
                break;
            }
            match self.remove_lane_log(log.attempt_id, seen).await {
                Ok(true) => total = total.saturating_sub(log.size),
                Ok(false) => {}
                Err(error) => {
                    warn!(attempt_id = %log.attempt_id, %error, "failed to remove lane log");
                }
            }
        }
        Ok(())
    }

    /// Returns the logs that nothing writes to, with their completion time. A log without a lane
    /// cannot be in use, so its age counts from its last change.
    async fn completed_logs(&self, logs: Vec<StoredLaneLog>) -> ForemandResult<Vec<CompletedLog>> {
        let ids = logs.iter().map(|log| log.attempt_id.to_string()).collect();
        let usage = self.core.store.lane_log_use(ids).await?;
        Ok(logs
            .into_iter()
            .filter(|log| !self.lane_logs.is_open(log.attempt_id))
            .filter_map(|log| {
                let seen = usage.get(&log.attempt_id.to_string()).copied();
                let completed_ms = match seen {
                    Some(LaneLogUse::InUse) => return None,
                    Some(LaneLogUse::Completed { at_ms, .. }) => at_ms,
                    None => log.modified_ms,
                };
                Some(CompletedLog {
                    completed_ms,
                    seen,
                    log,
                })
            })
            .collect())
    }

    /// Removes the log unless the attempt ran again since it was `seen`, even if that run has
    /// ended. Recording the removal first means that an interrupted one is repeated by the next
    /// sweep.
    async fn remove_lane_log(
        &self,
        attempt_id: Uuid,
        seen: Option<LaneLogUse>,
    ) -> ForemandResult<bool> {
        let id = attempt_id.to_string();
        let lock = self.attempt_locks.get(id.clone());
        let Ok(_guard) = lock.try_lock() else {
            return Ok(false);
        };
        let usage = self.core.store.lane_log_use(vec![id.clone()]).await?;
        if self.lane_logs.is_open(attempt_id) || usage.get(&id).copied() != seen {
            return Ok(false);
        }
        self.core.store.mark_lane_log_pruned(&id).await?;
        blocking_io(self.lane_logs.remove(attempt_id)).await?;
        Ok(true)
    }
}

async fn blocking_io<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> ForemandResult<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|err| ForemandError::TaskJoin(err.to_string()))?
        .map_err(ForemandError::Io)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

    use foreman_protocol::observability::{CaptureStatus, GenerationExitCode};
    use foreman_runtime::LocalPosixRuntime;
    use foreman_store::lanes::{LaneCapability, SpawnedLaneActivation};
    use foreman_store::test_support::{TempStore, make_repo, new_generation, starting_lane};
    use foreman_store::{CaptureResult, GenerationExit, LaneTransition, PortLeaseRecord};
    use foreman_test_support::AtomicClock;
    use tempfile::TempDir;

    use super::*;
    use crate::{
        DaemonConfig, DaemonCore, InMemoryBrokerClient, LaneIdentityPolicy, SidecarEndpoints,
    };

    const ID: Uuid = Uuid::from_u128(7);

    fn log_dir(tmp: &TempDir) -> (LaneLogDir, PathBuf, String) {
        let path = tmp.path().join("logs/lanes");
        (LaneLogDir::new(path.clone()), path, lane_log_file_name(ID))
    }

    #[test]
    fn logs_are_private_and_continue_behind_the_last_complete_record() {
        let tmp = TempDir::new().unwrap();
        let (logs, dir, name) = log_dir(&tmp);
        logs.open(&name).unwrap().append(b"one\n").unwrap();
        let mode = |path: &PathBuf| fs::metadata(path).unwrap().mode() & 0o7777;
        assert_eq!((mode(&dir), mode(&dir.join(&name))), (0o700, 0o600));

        let long = "x".repeat(REPAIR_BLOCK_BYTES as usize + 5);
        for (content, complete) in [
            ("one\ntwo\n".to_owned(), "one\ntwo\n"),
            ("one\n{\"cut".to_owned(), "one\n"),
            (format!("one\n{long}"), "one\n"),
            (long.clone(), ""),
        ] {
            fs::write(dir.join(&name), content).unwrap();
            let mut log = logs.open(&name).unwrap();
            assert_eq!(log.size(), complete.len() as u64);
            log.append(b"next\n").unwrap();
            let stored = fs::read_to_string(dir.join(&name)).unwrap();
            assert_eq!(stored, format!("{complete}next\n"));
        }
    }

    #[test]
    fn unsafe_files_are_refused_and_left_alone() {
        let tmp = TempDir::new().unwrap();
        let (logs, dir, name) = log_dir(&tmp);
        logs.open(&name).unwrap();
        let (path, victim) = (dir.join(&name), tmp.path().join("victim"));
        fs::write(&victim, "keep").unwrap();
        fs::set_permissions(&victim, fs::Permissions::from_mode(0o600)).unwrap();
        let plant: [(&str, &dyn Fn()); 4] = [
            ("symlink", &|| symlink(&victim, &path).unwrap()),
            ("hard link", &|| fs::hard_link(&victim, &path).unwrap()),
            ("directory", &|| fs::create_dir(&path).unwrap()),
            ("shared mode", &|| {
                fs::write(&path, "keep").unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
            }),
        ];
        for (kind, plant) in plant {
            let _ = fs::remove_file(&path);
            let _ = fs::remove_dir(&path);
            plant();
            assert!(logs.open(&name).is_err(), "{kind}");
            assert_eq!(fs::read_to_string(&victim).unwrap(), "keep", "{kind}");
        }
    }

    #[test]
    fn listing_and_removal_touch_only_attempt_logs() {
        let tmp = TempDir::new().unwrap();
        let (logs, dir, name) = log_dir(&tmp);
        logs.open(&name).unwrap().append(b"one\n").unwrap();
        for other in ["notes.jsonl", "00000000000000000000000000000007.jsonl", "x"] {
            fs::write(dir.join(other), "").unwrap();
        }
        let listed = logs.list().unwrap();
        assert_eq!(
            listed
                .iter()
                .map(|log| (log.attempt_id, log.size))
                .collect::<Vec<_>>(),
            [(ID, 4)]
        );
        for _ in 0..2 {
            logs.remove(&name).unwrap();
        }
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 3);

        fs::remove_dir_all(&dir).unwrap();
        logs.open(&name).unwrap();
        assert!(dir.join(&name).exists());
    }

    #[test]
    fn a_failed_append_leaves_no_partial_record_behind() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("log");
        fs::write(&path, "one\n").unwrap();
        let mut log = OpenLog {
            file: File::open(&path).unwrap(),
            size: 4,
        };
        assert!(log.append(b"two\n").is_err());
        assert_eq!(log.size(), 4);
        assert_eq!(fs::read_to_string(&path).unwrap(), "one\n");
    }

    #[test]
    fn a_truncated_log_continues_behind_the_kept_records() {
        let tmp = TempDir::new().unwrap();
        let (logs, dir, name) = log_dir(&tmp);
        let mut log = logs.open(&name).unwrap();
        log.append(b"one\n").unwrap();
        log.append(b"late\n").unwrap();
        for size in [4, 9] {
            log.truncate(size).unwrap();
            assert_eq!(log.size(), 4);
        }
        log.append(b"two\n").unwrap();
        assert_eq!(fs::read_to_string(dir.join(&name)).unwrap(), "one\ntwo\n");
    }

    struct UnreadableDir;

    impl LaneLogFiles for UnreadableDir {
        fn open(&self, _: &str) -> io::Result<Box<dyn LaneLogFile>> {
            Err(Errno::EIO.into())
        }

        fn list(&self) -> io::Result<Vec<StoredLaneLog>> {
            Err(Errno::EIO.into())
        }

        fn remove(&self, _: &str) -> io::Result<()> {
            Err(Errno::EIO.into())
        }
    }

    async fn store_with_expired_generation(started_ms: i64) -> TempStore {
        let store = TempStore::open().unwrap();
        store.upsert_repo(make_repo("acme/app")).await.unwrap();
        let lane = starting_lane("a1", "acme/app", 1, 1);
        store.insert_lane(lane).await.unwrap();
        let activation = SpawnedLaneActivation {
            generation: new_generation(started_ms),
            lease: PortLeaseRecord {
                slot: 1,
                attempt_id: "a1".into(),
                port_base: 51_000,
                port_count: 16,
                leased_at: foreman_store::format_rfc3339_utc(started_ms / 1000),
            },
            pid: 1,
            start_time_ns: Some(1),
            capability: LaneCapability::of_token("cap".to_owned(), "token", started_ms),
            route_update: None,
        };
        store.activate_spawned_lane(activation).await.unwrap();
        let exit = GenerationExit {
            generation: 1,
            exit_code: GenerationExitCode::Zero,
            ended_at_ms: Some(started_ms),
            duration_ms: None,
            first_observed_pr_ms: None,
            outcome: None,
            exit_cause: None,
            rounds_reported: None,
            followups_count: None,
            metrics: Default::default(),
        };
        let parked = LaneTransition::ParkedArmed { pr_number: Some(5) }.ending(vec![exit]);
        store.transition_lane("a1", parked).await.unwrap();
        let result = CaptureResult {
            status: CaptureStatus::Complete,
            bytes_captured: 0,
            bytes_dropped: 0,
        };
        store
            .finish_generation_capture("a1", 1, result)
            .await
            .unwrap();
        store
    }

    #[tokio::test]
    async fn an_unreadable_log_directory_is_reported_and_does_not_keep_expired_generations() {
        let now = 1_700_000_000;
        let store = store_with_expired_generation(now * 1000 - GENERATION_TTL_MS - 1).await;
        let mut config = DaemonConfig::in_dir(store.path().parent().unwrap());
        config.lane_identity = LaneIdentityPolicy::UnsafeCurrentUserForTests;
        config.ensure_directories().unwrap();
        let core = DaemonCore::new(
            config,
            store.store().clone(),
            Arc::new(InMemoryBrokerClient::new()),
            AtomicClock::arc(now),
            SidecarEndpoints::default(),
        )
        .unwrap();
        let runtime = Arc::new(LocalPosixRuntime::with_defaults().unwrap());
        let lifecycle = LaneLifecycle::new(Arc::new(core), runtime, None, None, None)
            .unwrap()
            .with_lane_log_files(Arc::new(UnreadableDir));

        let error = lifecycle.prune_lane_observability().await.unwrap_err();
        assert!(matches!(error, ForemandError::Io(error)
            if error.raw_os_error() == Some(Errno::EIO as i32)));
        let (_, rows) = store.lane_detail("a1", None, 10).await.unwrap().unwrap();
        assert!(rows.is_empty());
    }
}
