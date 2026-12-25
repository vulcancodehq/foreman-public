use std::ffi::OsStr;
use std::io::{self, ErrorKind, Write as _};
use std::os::fd::OwnedFd;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use foreman_git::GitError;
use foreman_git::path_guard::{
    open_child_dir, open_pinned_dir, remove_empty_dir_in_dir_fd, unlink_entry_in_dir_fd,
};
use foreman_ipc::read_regular_file_at_nofollow;
use foreman_protocol::validate_id;

use crate::baseline::BaselineKey;
use crate::diff::{MAX_ENCODED_PNG_BYTES, sha256_hex};
use crate::error::{QaError, QaResult};

pub(crate) struct BaselineFile {
    root: PathBuf,
    directories: [String; 4],
    filename: String,
}

impl BaselineFile {
    /// Drops a trailing `/` or `/.` from `root`, which would make the kernel follow a symlink there.
    pub(crate) fn new(root: &Path, key: &BaselineKey) -> Option<Self> {
        let (owner, name) = key.repo.split_once('/')?;
        let directories = [owner, name, key.base_sha.as_str(), key.scenario_id.as_str()];
        if !validate_id(&key.viewport_key) || !directories.into_iter().all(validate_id) {
            return None;
        }
        Some(Self {
            root: root.components().collect(),
            directories: directories.map(str::to_owned),
            filename: format!("{}.png", key.viewport_key),
        })
    }

    fn directory(&self) -> PathBuf {
        self.ancestor(self.directories.len())
    }

    fn ancestor(&self, depth: usize) -> PathBuf {
        let mut path = self.root.clone();
        path.extend(&self.directories[..depth]);
        path
    }

    /// Opens the directory `depth` levels below the root. Neither the root nor any level below it
    /// may be a symlink.
    fn open_ancestor(&self, depth: usize) -> io::Result<OwnedFd> {
        let root = open_pinned_dir(&self.root).map_err(|error| match error {
            GitError::IoPath { source, .. } => source,
            error => io::Error::other(error),
        })?;
        self.directories[..depth]
            .iter()
            .try_fold(root, |dir, name| {
                Ok(open_child_dir(&dir, OsStr::new(name))?)
            })
    }

    fn open_existing_ancestor(&self, depth: usize) -> QaResult<Option<OwnedFd>> {
        match self.open_ancestor(depth) {
            Ok(dir) => Ok(Some(dir)),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(error) => {
                let path = self.ancestor(depth);
                Err(GitError::io_path(path, error).into())
            }
        }
    }

    /// Unlinks the PNG, then its scenario and base commit directories while they are empty.
    /// Entries that are already missing count as removed. A symlinked directory, or a directory in
    /// place of the PNG, is an error.
    pub(crate) fn remove(&self) -> QaResult<()> {
        let [_, _, base_sha, scenario_id] = &self.directories;
        if let Some(dir) = self.open_existing_ancestor(4)? {
            unlink_entry_in_dir_fd(&dir, &self.directory(), OsStr::new(&self.filename))?;
        }
        for (depth, entry) in [(3, scenario_id), (2, base_sha)] {
            if let Some(dir) = self.open_existing_ancestor(depth)?
                && !remove_empty_dir_in_dir_fd(&dir, &self.ancestor(depth), OsStr::new(entry))?
            {
                break;
            }
        }
        Ok(())
    }

    pub(super) async fn load(self, expected_sha: String) -> Option<Vec<u8>> {
        tokio::task::spawn_blocking(move || {
            let dir = self.open_ancestor(self.directories.len()).ok()?;
            let display = self.directory().join(&self.filename);
            let bytes = read_regular_file_at_nofollow(
                &dir,
                &self.filename,
                &display,
                MAX_ENCODED_PNG_BYTES,
            )
            .ok()?;
            (sha256_hex(&bytes) == expected_sha).then_some(bytes)
        })
        .await
        .ok()
        .flatten()
    }

    pub(super) async fn persist(self, png: Vec<u8>) -> QaResult<(Vec<u8>, String)> {
        tokio::task::spawn_blocking(move || {
            let dir = self.directory();
            std::fs::create_dir_all(&dir).map_err(|error| {
                QaError::Capture(format!("create baseline dir {}: {error}", dir.display()))
            })?;
            let destination = dir.join(&self.filename);
            let temporary = dir.join(format!(".{}.{}.tmp", self.filename, uuid::Uuid::new_v4()));
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temporary)
                .map_err(|error| {
                    QaError::Capture(format!(
                        "create baseline temp {}: {error}",
                        temporary.display()
                    ))
                })?;
            let result = file
                .write_all(&png)
                .and_then(|()| file.sync_all())
                .and_then(|()| std::fs::rename(&temporary, &destination));
            if let Err(error) = result {
                let _ = std::fs::remove_file(&temporary);
                return Err(QaError::Capture(format!(
                    "persist baseline {}: {error}",
                    destination.display()
                )));
            }
            Ok((png, dir.to_string_lossy().into_owned()))
        })
        .await
        .map_err(|error| QaError::Capture(format!("baseline persist task failed: {error}")))?
    }
}
