use std::fs::File;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use nix::errno::Errno;
use nix::fcntl::{AtFlags, OFlag, openat};
use nix::sys::stat::{FileStat, Mode, SFlag, fstat, fstatat};
use nix::unistd::{UnlinkatFlags, unlinkat};
use uuid::Uuid;

use crate::config::read_dir_names_at;
use crate::peer::current_euid;
use crate::privilege::{ensure_private_dir, has_extended_acl};

const TAIL_BLOCK_BYTES: u64 = 64 * 1024;
const SUFFIX: &str = ".jsonl";

/// Accepts only the hyphenated lowercase form, so that an ID names exactly one file.
pub fn canonical_transcript_id(id: &str) -> Option<Uuid> {
    Uuid::try_parse(id)
        .ok()
        .filter(|uuid| uuid.to_string() == id)
}

fn file_name(id: Uuid) -> String {
    format!("{id}{SUFFIX}")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredTranscript {
    pub id: Uuid,
    pub size: u64,
    pub modified_ms: i64,
}

/// A `0700` directory of transcripts that stays open once it is used.
#[derive(Debug)]
pub struct TranscriptDir {
    path: PathBuf,
    private_parent: bool,
    dir: Mutex<Option<Arc<OwnedFd>>>,
}

impl TranscriptDir {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            private_parent: false,
            dir: Mutex::default(),
        }
    }

    /// Creates a missing parent at `0700` instead of `0755`. An existing one is left as it is.
    pub fn with_private_parent(mut self) -> Self {
        self.private_parent = true;
        self
    }

    fn dir(&self) -> io::Result<Arc<OwnedFd>> {
        let mut dir = self.dir.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(open) = &*dir {
            return Ok(Arc::clone(open));
        }
        if self.private_parent
            && let Some(parent) = self.path.parent()
            && !parent.exists()
        {
            ensure_private_dir(parent).map_err(io::Error::other)?;
        }
        let open = Arc::new(ensure_private_dir(&self.path).map_err(io::Error::other)?);
        *dir = Some(Arc::clone(&open));
        Ok(open)
    }

    fn open_file(&self, id: Uuid, flags: OFlag) -> io::Result<(File, FileStat)> {
        let name = file_name(id);
        let flags = flags | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
        let mode = Mode::S_IRUSR | Mode::S_IWUSR;
        let file = File::from(openat(self.dir()?.as_ref(), name.as_str(), flags, mode)?);
        let stat = fstat(&file)?;
        if !is_private_file(&stat) || has_extended_acl(&file)? {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("{name} is not a private regular file with a single link"),
            ));
        }
        Ok((file, stat))
    }

    /// Opens a transcript for appending behind its last complete record, creating it if needed.
    pub fn open(&self, id: Uuid) -> io::Result<TranscriptFile> {
        let flags = OFlag::O_CREAT | OFlag::O_RDWR;
        let (file, stat) = match self.open_file(id, flags) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                *self.dir.lock().unwrap_or_else(PoisonError::into_inner) = None;
                self.open_file(id, flags)?
            }
            opened => opened?,
        };
        let size = file_size(&stat);
        let complete = complete_len(&file, size)?;
        if complete < size {
            file.set_len(complete)?;
        }
        Ok(TranscriptFile {
            file,
            size: complete,
        })
    }

    /// Opens a transcript for reading. Returns `None` if there is none.
    pub(super) fn open_read(&self, id: Uuid) -> io::Result<Option<(File, FileStat)>> {
        match self.open_file(id, OFlag::O_RDONLY) {
            Ok(opened) => Ok(Some(opened)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Lists the transcripts and ignores all other files.
    pub fn list(&self) -> io::Result<Vec<StoredTranscript>> {
        let dir = self.dir()?;
        let names = read_dir_names_at(&dir, &self.path).map_err(io::Error::other)?;
        let mut stored = Vec::with_capacity(names.len());
        for name in names {
            let Some(id) = name.strip_suffix(SUFFIX).and_then(canonical_transcript_id) else {
                continue;
            };
            match fstatat(dir.as_ref(), name.as_str(), AtFlags::AT_SYMLINK_NOFOLLOW) {
                Ok(stat) => stored.push(StoredTranscript {
                    id,
                    size: file_size(&stat),
                    modified_ms: stat.st_mtime.saturating_mul(1000),
                }),
                Err(Errno::ENOENT) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(stored)
    }

    /// Removes a transcript. A missing one counts as removed.
    pub fn remove(&self, id: Uuid) -> io::Result<()> {
        let name = file_name(id);
        match unlinkat(
            self.dir()?.as_ref(),
            name.as_str(),
            UnlinkatFlags::NoRemoveDir,
        ) {
            Ok(()) | Err(Errno::ENOENT) => Ok(()),
            Err(error) => Err(error.into()),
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

pub(super) fn file_size(stat: &FileStat) -> u64 {
    u64::try_from(stat.st_size).unwrap_or(0)
}

/// Length up to and including the last newline.
pub(super) fn complete_len(file: &File, size: u64) -> io::Result<u64> {
    let mut end = size;
    let mut block = Vec::new();
    while end > 0 {
        let start = end.saturating_sub(TAIL_BLOCK_BYTES);
        block.resize((end - start) as usize, 0);
        file.read_exact_at(&mut block, start)?;
        if let Some(at) = block.iter().rposition(|&b| b == b'\n') {
            return Ok(start + at as u64 + 1);
        }
        end = start;
    }
    Ok(0)
}

/// An open transcript that ends with a complete record.
#[derive(Debug)]
pub struct TranscriptFile {
    file: File,
    size: u64,
}

impl TranscriptFile {
    pub fn size(&self) -> u64 {
        self.size
    }

    /// Appends one record, or leaves the transcript as it was.
    pub fn append(&mut self, record: &[u8]) -> io::Result<()> {
        if let Err(error) = self.file.write_all_at(record, self.size) {
            let _ = self.file.set_len(self.size);
            return Err(error);
        }
        self.size += record.len() as u64;
        Ok(())
    }

    /// Cuts the transcript back to `size`, the end of an earlier record. Never extends it.
    pub fn truncate(&mut self, size: u64) -> io::Result<()> {
        if size < self.size {
            self.file.set_len(size)?;
            self.size = size;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

    use tempfile::TempDir;

    use super::*;

    const ID: Uuid = Uuid::from_u128(7);

    #[test]
    fn transcripts_are_private_and_continue_behind_the_last_complete_record() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("transcripts");
        let dir = TranscriptDir::new(path.clone());
        dir.open(ID).unwrap().append(b"one\n").unwrap();
        let file = path.join(file_name(ID));
        let mode = |path: &PathBuf| fs::metadata(path).unwrap().mode() & 0o7777;
        assert_eq!((mode(&path), mode(&file)), (0o700, 0o600));

        let long = "x".repeat(TAIL_BLOCK_BYTES as usize + 5);
        for (content, complete) in [
            ("one\ntwo\n".to_owned(), "one\ntwo\n"),
            ("one\n{\"cut".to_owned(), "one\n"),
            (format!("one\n{long}"), "one\n"),
            (long.clone(), ""),
        ] {
            fs::write(&file, content).unwrap();
            let mut transcript = dir.open(ID).unwrap();
            assert_eq!(transcript.size(), complete.len() as u64);
            transcript.append(b"next\n").unwrap();
            assert_eq!(
                fs::read_to_string(&file).unwrap(),
                format!("{complete}next\n")
            );
        }
        fs::remove_dir_all(&path).unwrap();
        dir.open(ID).unwrap();
        assert!(file.exists());
    }

    #[test]
    fn unsafe_files_are_refused_and_left_alone() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("transcripts");
        let dir = TranscriptDir::new(path.clone());
        dir.open(ID).unwrap();
        let (file, victim) = (path.join(file_name(ID)), tmp.path().join("victim"));
        fs::write(&victim, "keep").unwrap();
        fs::set_permissions(&victim, fs::Permissions::from_mode(0o600)).unwrap();
        let plant: [(&str, &dyn Fn()); 4] = [
            ("symlink", &|| symlink(&victim, &file).unwrap()),
            ("hard link", &|| fs::hard_link(&victim, &file).unwrap()),
            ("directory", &|| fs::create_dir(&file).unwrap()),
            ("shared mode", &|| {
                fs::write(&file, "keep").unwrap();
                fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
            }),
        ];
        for (kind, plant) in plant {
            let _ = fs::remove_file(&file);
            let _ = fs::remove_dir(&file);
            plant();
            assert!(dir.open(ID).is_err(), "{kind}");
            assert!(dir.open_read(ID).is_err(), "{kind}");
            assert_eq!(fs::read_to_string(&victim).unwrap(), "keep", "{kind}");
        }
    }

    #[test]
    fn only_canonical_ids_name_a_transcript() {
        let id = Uuid::from_u128(0xabc).to_string();
        assert_eq!(canonical_transcript_id(&id), Some(Uuid::from_u128(0xabc)));
        for other in [
            id.to_uppercase(),
            id.replace('-', ""),
            format!("{{{id}}}"),
            format!("urn:uuid:{id}"),
            format!("../{id}"),
            format!("{id}/x"),
            String::new(),
        ] {
            assert_eq!(canonical_transcript_id(&other), None, "{other}");
        }
    }

    #[test]
    fn listing_and_removal_touch_only_transcripts() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("transcripts");
        let dir = TranscriptDir::new(path.clone());
        dir.open(ID).unwrap().append(b"one\n").unwrap();
        for other in ["notes.jsonl", "00000000000000000000000000000007.jsonl", "x"] {
            fs::write(path.join(other), "").unwrap();
        }
        let listed = dir.list().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!((listed[0].id, listed[0].size), (ID, 4));
        for _ in 0..2 {
            dir.remove(ID).unwrap();
        }
        assert_eq!(fs::read_dir(&path).unwrap().count(), 3);
    }

    #[test]
    fn a_failed_append_leaves_no_partial_record_behind() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("transcript");
        fs::write(&path, "one\n").unwrap();
        let mut transcript = TranscriptFile {
            file: File::open(&path).unwrap(),
            size: 4,
        };
        assert!(transcript.append(b"two\n").is_err());
        assert_eq!(transcript.size(), 4);
        assert_eq!(fs::read_to_string(&path).unwrap(), "one\n");
    }
}
