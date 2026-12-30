//! The private lane log directory: trusted opens, tail repair and retention.

use std::io;
use std::path::PathBuf;

use foreman_ipc::transcript::{TranscriptDir, TranscriptFile, canonical_transcript_id};
use foreman_store::LaneLogUse;
use tracing::warn;
use uuid::Uuid;

use super::LaneLifecycle;
use crate::error::{ForemandError, ForemandResult};

const DAY_MS: i64 = 86_400_000;
const LOG_TTL_MS: i64 = 14 * DAY_MS;
const LOG_DIR_TARGET_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const GENERATION_TTL_MS: i64 = 90 * DAY_MS;
const PRUNE_BATCH: u32 = 1000;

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
pub struct LaneLogDir(TranscriptDir);

impl LaneLogDir {
    pub fn new(path: PathBuf) -> Self {
        Self(TranscriptDir::new(path).with_private_parent())
    }
}

fn attempt_id(name: &str) -> io::Result<Uuid> {
    name.strip_suffix(".jsonl")
        .and_then(canonical_transcript_id)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{name:?} is not a lane log file name"),
            )
        })
}

impl LaneLogFiles for LaneLogDir {
    fn open(&self, name: &str) -> io::Result<Box<dyn LaneLogFile>> {
        Ok(Box::new(self.0.open(attempt_id(name)?)?))
    }

    fn list(&self) -> io::Result<Vec<StoredLaneLog>> {
        let stored = self.0.list()?;
        Ok(stored
            .into_iter()
            .map(|log| StoredLaneLog {
                attempt_id: log.id,
                size: log.size,
                modified_ms: log.modified_ms,
            })
            .collect())
    }

    fn remove(&self, name: &str) -> io::Result<()> {
        self.0.remove(attempt_id(name)?)
    }
}

impl LaneLogFile for TranscriptFile {
    fn size(&self) -> u64 {
        TranscriptFile::size(self)
    }

    fn append(&mut self, record: &[u8]) -> io::Result<()> {
        TranscriptFile::append(self, record)
    }

    fn truncate(&mut self, size: u64) -> io::Result<()> {
        TranscriptFile::truncate(self, size)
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
    use std::sync::Arc;

    use foreman_protocol::observability::{CaptureStatus, GenerationExitCode, lane_log_file_name};
    use foreman_runtime::LocalPosixRuntime;
    use foreman_store::lanes::{LaneCapability, SpawnedLaneActivation};
    use foreman_store::test_support::{TempStore, make_repo, new_generation, starting_lane};
    use foreman_store::{CaptureResult, GenerationExit, LaneTransition, PortLeaseRecord};
    use foreman_test_support::AtomicClock;
    use nix::errno::Errno;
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

        let long = "x".repeat(64 * 1024 + 5);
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
    fn missing_parents_are_created_private_and_existing_ones_are_kept() {
        let tmp = TempDir::new().unwrap();
        let (logs, dir, name) = log_dir(&tmp);
        let parent = dir.parent().unwrap();
        let mode = || fs::metadata(parent).unwrap().mode() & 0o7777;
        for _ in 0..2 {
            logs.open(&name).unwrap();
            assert_eq!(mode(), 0o700);
            fs::remove_dir_all(parent).unwrap();
        }
        fs::create_dir(parent).unwrap();
        fs::set_permissions(parent, fs::Permissions::from_mode(0o755)).unwrap();
        logs.open(&name).unwrap();
        assert_eq!(mode(), 0o755);
    }

    #[test]
    fn only_canonical_log_names_are_opened_or_removed() {
        let tmp = TempDir::new().unwrap();
        let (logs, dir, _) = log_dir(&tmp);
        let id = Uuid::from_u128(0xabc);
        logs.open(&lane_log_file_name(id)).unwrap();
        for name in [
            id.to_string(),
            format!("{}.jsonl", id.simple()),
            format!("{}.jsonl", id.to_string().to_uppercase()),
            format!("../{id}.jsonl"),
            String::new(),
        ] {
            for refused in [logs.open(&name).map(drop), logs.remove(&name)] {
                let kind = refused.unwrap_err().kind();
                assert_eq!(kind, io::ErrorKind::InvalidInput, "{name}");
            }
        }
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        assert_eq!(fs::read_dir(dir.parent().unwrap()).unwrap().count(), 1);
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
            SidecarEndpoints::in_dir(store.path().parent().unwrap()),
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
