use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use foreman_ipc::{open_subdir_nofollow, read_regular_file_at_nofollow};
use foreman_protocol::validate_id;

use crate::baseline::BaselineKey;
use crate::diff::{MAX_ENCODED_PNG_BYTES, sha256_hex};
use crate::error::{QaError, QaResult};

pub(super) struct BaselineFile {
    root: PathBuf,
    directories: [String; 4],
    filename: String,
}

impl BaselineFile {
    pub(super) fn new(root: &Path, key: &BaselineKey) -> Option<Self> {
        let (owner, name) = key.repo.split_once('/')?;
        let directories = [owner, name, key.base_sha.as_str(), key.scenario_id.as_str()];
        if !validate_id(&key.viewport_key) || !directories.into_iter().all(validate_id) {
            return None;
        }
        Some(Self {
            root: root.to_path_buf(),
            directories: directories.map(str::to_owned),
            filename: format!("{}.png", key.viewport_key),
        })
    }

    fn directory(&self) -> PathBuf {
        let mut path = self.root.clone();
        path.extend(&self.directories);
        path
    }

    pub(super) async fn load(self, expected_sha: String) -> Option<Vec<u8>> {
        tokio::task::spawn_blocking(move || {
            let directories = self.directories.each_ref().map(String::as_str);
            let dir = open_subdir_nofollow(&self.root, &directories).ok()?;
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
