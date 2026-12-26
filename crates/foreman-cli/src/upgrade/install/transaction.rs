use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use foreman_ipc::current_euid;
use nix::errno::Errno;
use nix::fcntl::AtFlags;
use nix::sys::stat::{FileStat, Mode, fchmod, fstat, fstatat, mkdirat};
use nix::unistd::{Gid, Uid, UnlinkatFlags, fchown, unlinkat};

use crate::atomic_rename::{RenameMode, rename_at};

use super::dirs::{InstallDir, open_child};
use super::source::{SourceDir, names, write_file};

#[derive(Default)]
pub(in crate::upgrade) struct InstallTransaction {
    groups: Vec<PendingDirectory>,
}

impl InstallTransaction {
    pub(super) fn stage_native(&mut self, bundle: &SourceDir, prefix: &Path) -> Result<(), String> {
        let sources = || -> io::Result<_> {
            let bin = bundle.directory(OsStr::new("bin"))?;
            let share = bundle
                .directory(OsStr::new("share"))?
                .directory(OsStr::new("foreman"))?;
            Ok((bin, share))
        };
        let (source_bin, source_share) =
            sources().map_err(|e| format!("invalid native bundle: {e}"))?;
        let prefix = InstallDir::create_prefix(prefix, bundle.owner)?;
        let bin = prefix.create_child("bin")?;
        let share = prefix.create_child("share")?;
        bin.file
            .lock()
            .map_err(|err| format!("cannot lock {}: {err}", bin.path.display()))?;
        let mut binaries = PendingDirectory::new(bin)?;
        let mut shared_files = PendingDirectory::new(share)?;
        for binary in super::super::NATIVE_BINARIES {
            if super::super::LATER_BINARIES.contains(&binary)
                && !source_bin
                    .contains(OsStr::new(binary))
                    .map_err(|e| format!("invalid native bundle: {e}"))?
            {
                continue;
            }
            binaries
                .stage_binary(&source_bin, OsStr::new(binary))
                .map_err(|e| format!("failed staging binary {binary}: {e}"))?;
        }
        let name = OsStr::new("foreman");
        source_share
            .copy_into(&shared_files.file, name)
            .map_err(|e| format!("failed staging share/foreman: {e}"))?;
        shared_files
            .entries
            .push((name.to_owned(), DestinationKind::NativeDirectory));
        self.groups.extend([binaries, shared_files]);
        Ok(())
    }

    pub(in crate::upgrade) fn stage_installed(
        &mut self,
        source: File,
        dest: &Path,
        mode: u32,
        owner: u32,
    ) -> Result<bool, String> {
        let (parent, name) = super::parent_name(dest).map_err(|e| e.to_string())?;
        match std::fs::symlink_metadata(dest) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(err) => return Err(format!("cannot read {}: {err}", dest.display())),
            Ok(_) => {}
        }
        let directory = InstallDir::open_trusted(parent, owner)?;
        let Some(old) = stat_if_present(&directory.file, name).map_err(|e| e.to_string())? else {
            return Ok(false);
        };
        if !owned_regular(&old, owner) {
            return Err(format!(
                "refusing to replace untrusted installation at {}",
                dest.display()
            ));
        }
        let mut group = PendingDirectory::new(directory)?;
        let prepare = || -> io::Result<()> {
            let file = write_file(source, &group.file, name, mode)?;
            if current_euid() == 0 {
                fchown(
                    &file,
                    Some(Uid::from_raw(owner)),
                    Some(Gid::from_raw(old.st_gid)),
                )?;
            }
            file.sync_all()
        };
        prepare().map_err(|e| format!("failed refreshing {}: {e}", dest.display()))?;
        group
            .entries
            .push((name.to_owned(), DestinationKind::Installed(old)));
        self.groups.push(group);
        Ok(true)
    }

    pub(in crate::upgrade) fn publish(mut self) -> Result<(), String> {
        match publish_groups(&self.groups) {
            Ok(()) => Ok(()),
            Err(failure) if failure.rollback_errors.is_empty() => Err(failure.detail),
            Err(failure) => {
                let paths = self
                    .groups
                    .iter_mut()
                    .map(|dir| {
                        dir.retain = true;
                        dir.parent.path.join(&dir.name).display().to_string()
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                Err(format!(
                    "{}; rollback failed: {}; previous entries retained in {paths}",
                    failure.detail,
                    failure.rollback_errors.join("; ")
                ))
            }
        }
    }
}

struct PendingDirectory {
    parent: InstallDir,
    file: File,
    name: OsString,
    entries: Vec<(OsString, DestinationKind)>,
    retain: bool,
}

impl PendingDirectory {
    fn new(parent: InstallDir) -> Result<Self, String> {
        let pending = tempfile::Builder::new()
            .prefix(".foreman-upgrade-")
            .disable_cleanup(true)
            .make_in(&parent.path, |path| -> io::Result<(File, OsString)> {
                let (_, name) = super::parent_name(path)?;
                mkdirat(&parent.file, name, Mode::S_IRWXU)?;
                let file = open_child(&parent.file, name)?;
                if file.metadata()?.uid() != current_euid() {
                    return Err(io::Error::other(
                        "staging directory has an unexpected owner",
                    ));
                }
                fchmod(&file, Mode::S_IRWXU)?;
                Ok((file, name.to_owned()))
            })
            .map_err(|e| format!("failed to stage files under {}: {e}", parent.path.display()))?;
        let ((file, name), _) = pending.into_parts();
        Ok(Self {
            parent,
            file,
            name,
            entries: Vec::new(),
            retain: false,
        })
    }

    fn stage_binary(&mut self, source: &SourceDir, name: &OsStr) -> io::Result<()> {
        write_file(source.file(name)?, &self.file, name, 0o755)?;
        self.entries
            .push((name.to_owned(), DestinationKind::NativeFile));
        Ok(())
    }

    fn publish(&self, name: &OsStr, kind: &DestinationKind) -> io::Result<RenameMode> {
        let old = stat_if_present(&self.parent.file, name)?;
        if !kind.accepts(old.as_ref()) {
            return Err(io::Error::other(
                "destination has an unexpected type, owner or identity",
            ));
        }
        let mode = if old.is_some() {
            RenameMode::Exchange
        } else {
            RenameMode::Exclusive
        };
        rename_at(
            self.file.as_fd(),
            name,
            self.parent.file.as_fd(),
            name,
            mode,
        )?;
        Ok(mode)
    }

    fn rollback(&self, name: &OsStr, mode: RenameMode) -> io::Result<()> {
        rename_at(
            self.parent.file.as_fd(),
            name,
            self.file.as_fd(),
            name,
            mode,
        )
    }
}

impl Drop for PendingDirectory {
    fn drop(&mut self) {
        if self.retain {
            return;
        }
        let _ = remove_contents(&self.file);
        if let Ok(Some(found)) = stat_if_present(&self.parent.file, &self.name)
            && fstat(&self.file)
                .is_ok_and(|opened| (opened.st_dev, opened.st_ino) == (found.st_dev, found.st_ino))
        {
            let _ = unlinkat(
                &self.parent.file,
                self.name.as_os_str(),
                UnlinkatFlags::RemoveDir,
            );
        }
    }
}

fn remove_contents(dir: &File) -> io::Result<()> {
    for name in names(dir)? {
        let stat = fstatat(dir, name.as_os_str(), AtFlags::AT_SYMLINK_NOFOLLOW)?;
        let flags = if stat.st_mode & libc::S_IFMT == libc::S_IFDIR {
            remove_contents(&open_child(dir, &name)?)?;
            UnlinkatFlags::RemoveDir
        } else {
            UnlinkatFlags::NoRemoveDir
        };
        unlinkat(dir, name.as_os_str(), flags)?;
    }
    Ok(())
}

enum DestinationKind {
    NativeDirectory,
    NativeFile,
    Installed(FileStat),
}

impl DestinationKind {
    fn accepts(&self, current: Option<&FileStat>) -> bool {
        match (self, current) {
            (Self::Installed(expected), Some(meta)) => {
                (meta.st_dev, meta.st_ino) == (expected.st_dev, expected.st_ino)
                    && owned_regular(meta, expected.st_uid)
            }
            (Self::Installed(_), None) => false,
            (_, None) => true,
            (Self::NativeDirectory, Some(meta)) => meta.st_mode & libc::S_IFMT == libc::S_IFDIR,
            (Self::NativeFile, Some(meta)) => {
                matches!(meta.st_mode & libc::S_IFMT, libc::S_IFREG | libc::S_IFLNK)
            }
        }
    }
}

fn owned_regular(meta: &FileStat, owner: u32) -> bool {
    meta.st_mode & libc::S_IFMT == libc::S_IFREG
        && meta.st_uid == owner
        && meta.st_mode & 0o022 == 0
}

fn stat_if_present(dir: &File, name: &OsStr) -> io::Result<Option<FileStat>> {
    match fstatat(dir, name, AtFlags::AT_SYMLINK_NOFOLLOW) {
        Ok(meta) => Ok(Some(meta)),
        Err(Errno::ENOENT) => Ok(None),
        Err(err) => Err(err.into()),
    }
}

struct PublishFailure {
    detail: String,
    rollback_errors: Vec<String>,
}

fn publish_groups(groups: &[PendingDirectory]) -> Result<(), PublishFailure> {
    let mut applied = Vec::new();
    for dir in groups {
        for (name, kind) in &dir.entries {
            match dir.publish(name, kind) {
                Ok(mode) => applied.push((dir, name, mode)),
                Err(err) => {
                    let rollback_errors = applied
                        .into_iter()
                        .rev()
                        .filter_map(|(dir, name, mode)| {
                            dir.rollback(name, mode).err().map(|err| {
                                format!("{}: {err}", dir.parent.path.join(name).display())
                            })
                        })
                        .collect();
                    return Err(PublishFailure {
                        detail: format!(
                            "failed installing {}: {err}",
                            dir.parent.path.join(name).display()
                        ),
                        rollback_errors,
                    });
                }
            }
        }
    }
    Ok(())
}
