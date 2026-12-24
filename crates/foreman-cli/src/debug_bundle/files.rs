//! The files of a bundle: created exclusively below one new directory, within one byte limit.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

use foreman_ipc::cli::CliError;
use serde::Serialize;

use crate::new_path::{create_dir, new_dir, new_file};

/// Space kept for the manifest, unless the limit is small.
const MANIFEST_RESERVE: u64 = 64 * 1024;

const ARRAY_END: &[u8] = b"\n]\n";
const EMPTY_ARRAY: &[u8] = b"[]\n";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Dir {
    Lane,
    Reviews,
    Qa,
    Screens,
}

impl Dir {
    const fn path(self) -> &'static str {
        match self {
            Self::Lane => "lane",
            Self::Reviews => "reviews",
            Self::Qa => "qa",
            Self::Screens => "qa/screens",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Layout {
    /// One JSON value per line.
    Lines,
    /// One JSON array.
    Array,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct FileEntry {
    path: String,
    bytes: u64,
    truncated: bool,
}

/// A file that is created with its first row. A row that does not fit ends it.
pub(super) struct BundleFile {
    dir: Dir,
    name: String,
    layout: Layout,
    out: Option<BufWriter<File>>,
    bytes: u64,
    truncated: bool,
    /// Rows are missing even if the file has none.
    left_out: bool,
}

impl BundleFile {
    pub(super) fn new(dir: Dir, name: impl Into<String>, layout: Layout) -> Self {
        Self {
            dir,
            name: name.into(),
            layout,
            out: None,
            bytes: 0,
            truncated: false,
            left_out: false,
        }
    }

    /// Records that the rows end early for another reason than the limit.
    pub(super) fn cut_off(&mut self) {
        self.truncated = true;
    }

    /// Records that rows are missing even if the file has none.
    pub(super) fn leave_out(&mut self) {
        self.truncated = true;
        self.left_out = true;
    }
}

pub(super) struct Bundle {
    path: PathBuf,
    root: File,
    lane: File,
    reviews: File,
    qa: File,
    screens: File,
    max_bytes: u64,
    /// Bytes of all files, and those promised to the ends of open arrays.
    spent: u64,
    /// A row did not fit.
    full: bool,
    pub(super) files: Vec<FileEntry>,
    /// Paths of files that lack content or were not created.
    pub(super) incomplete: Vec<String>,
}

impl Bundle {
    /// Creates `path` and its subdirectories. Refuses anything that exists, links included.
    pub(super) fn create(path: &Path, max_bytes: u64) -> Result<Self, CliError> {
        let fail = |error: io::Error| {
            CliError::runtime(format!(
                "cannot create the bundle {}: {error}",
                path.display()
            ))
        };
        let root = create_dir(path).map_err(fail)?;
        let subdir = |parent: &File, name: &str| new_dir(parent, OsStr::new(name)).map_err(fail);
        let qa = subdir(&root, "qa")?;
        Ok(Self {
            path: path.to_path_buf(),
            lane: subdir(&root, "lane")?,
            reviews: subdir(&root, "reviews")?,
            screens: subdir(&qa, "screens")?,
            qa,
            root,
            max_bytes,
            spent: 0,
            full: false,
            files: Vec::new(),
            incomplete: Vec::new(),
        })
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn is_full(&self) -> bool {
        self.full
    }

    fn room(&self) -> u64 {
        let reserve = MANIFEST_RESERVE.min(self.max_bytes / 2);
        (self.max_bytes - reserve).saturating_sub(self.spent)
    }

    fn fail(&self, name: &str, error: impl std::fmt::Display) -> CliError {
        let path = self.path.join(name);
        CliError::runtime(format!("cannot write {}: {error}", path.display()))
    }

    fn create_file(&self, dir: &File, name: &str) -> Result<BufWriter<File>, CliError> {
        new_file(dir, OsStr::new(name))
            .map(BufWriter::new)
            .map_err(|error| self.fail(name, error))
    }

    /// Adds a row, or returns `false` and ends the file when it does not fit.
    pub(super) fn add(&mut self, file: &mut BundleFile, row: &str) -> Result<bool, CliError> {
        if file.truncated {
            return Ok(false);
        }
        let first = file.out.is_none();
        let (before, after, end): (&[u8], &[u8], &[u8]) = match (file.layout, first) {
            (Layout::Lines, _) => (b"", b"\n", b""),
            (Layout::Array, true) => (b"[\n", b"", ARRAY_END),
            (Layout::Array, false) => (b",\n", b"", b""),
        };
        let bytes = (before.len() + row.len() + after.len()) as u64;
        let cost = bytes + end.len() as u64;
        if cost > self.room() {
            file.leave_out();
            self.full = true;
            return Ok(false);
        }
        let mut out = match file.out.take() {
            Some(out) => out,
            None => self.create_file(self.dir(file.dir), &file.name)?,
        };
        for part in [before, row.as_bytes(), after] {
            out.write_all(part)
                .map_err(|error| self.fail(&file.name, error))?;
        }
        file.out = Some(out);
        file.bytes += bytes;
        self.spent += cost;
        Ok(true)
    }

    /// Completes the file and records it. An array without rows is written as an empty one. Any other
    /// file without rows does not exist.
    pub(super) fn finish(&mut self, mut file: BundleFile) -> Result<(), CliError> {
        let path = format!("{}/{}", file.dir.path(), file.name);
        let mut end = ARRAY_END;
        if file.out.is_none() && file.layout == Layout::Array && !file.truncated {
            end = EMPTY_ARRAY;
            if self.room() < end.len() as u64 {
                file.left_out = true;
            } else {
                file.out = Some(self.create_file(self.dir(file.dir), &file.name)?);
                self.spent += end.len() as u64;
            }
        }
        if file.left_out || (file.truncated && file.out.is_some()) {
            self.incomplete.push(path.clone());
        }
        let Some(mut out) = file.out.take() else {
            return Ok(());
        };
        if file.layout == Layout::Array {
            out.write_all(end)
                .map_err(|error| self.fail(&file.name, error))?;
            file.bytes += end.len() as u64;
        }
        out.flush().map_err(|error| self.fail(&file.name, error))?;
        self.files.push(FileEntry {
            path,
            bytes: file.bytes,
            truncated: file.truncated,
        });
        Ok(())
    }

    fn dir(&self, dir: Dir) -> &File {
        match dir {
            Dir::Lane => &self.lane,
            Dir::Reviews => &self.reviews,
            Dir::Qa => &self.qa,
            Dir::Screens => &self.screens,
        }
    }

    /// Space that is left for the manifest.
    pub(super) fn manifest_room(&self) -> u64 {
        self.max_bytes - self.spent
    }

    /// Writes the manifest that `render` makes from the total size, its own included. Returns that
    /// size.
    pub(super) fn write_manifest(
        &self,
        name: &str,
        render: impl Fn(u64) -> Result<String, CliError>,
    ) -> Result<u64, CliError> {
        let mut total = self.spent;
        let manifest = loop {
            let manifest = render(total)?;
            let sum = self.spent + manifest.len() as u64;
            if sum == total {
                break manifest;
            }
            total = sum;
        };
        if total > self.max_bytes {
            return Err(self.fail(name, "it does not fit --max-bytes"));
        }
        let mut out = self.create_file(&self.root, name)?;
        out.write_all(manifest.as_bytes())
            .and_then(|()| out.flush())
            .map_err(|error| self.fail(name, error))?;
        Ok(total)
    }
}
