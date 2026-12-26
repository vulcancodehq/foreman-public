use std::ffi::{OsStr, OsString};
use std::fs::{self, File, Metadata, Permissions};
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use foreman_ipc::{current_euid, normalize_lexical, open_trusted_dir_chain};
use nix::dir::Dir;
use nix::errno::Errno;
use nix::fcntl::{AtFlags, OFlag, open, openat, readlinkat};
use nix::sys::stat::{Mode, fstatat};

use super::dirs::{DIR_FLAGS, InstallDir, make_child, open_child};

const INPUT_FLAGS: OFlag = OFlag::O_RDONLY
    .union(OFlag::O_NOFOLLOW)
    .union(OFlag::O_NONBLOCK)
    .union(OFlag::O_CLOEXEC);
const OUTPUT_FLAGS: OFlag = OFlag::O_WRONLY
    .union(OFlag::O_CREAT)
    .union(OFlag::O_EXCL)
    .union(OFlag::O_NOFOLLOW)
    .union(OFlag::O_CLOEXEC);

pub(in crate::upgrade) struct SharedAssets {
    dir: Option<SourceDir>,
}

impl SharedAssets {
    pub(in crate::upgrade) fn open(root: &Path) -> Result<Self, String> {
        let owner = current_euid();
        let Some(share) = InstallDir::open_prefix(&root.join("share"), owner)? else {
            return Ok(Self { dir: None });
        };
        let name = OsStr::new("foreman");
        let path = share.path.join(name);
        let error = |err: io::Error| format!("{}: {err}", path.display());
        let dir = match open_child(&share.file, name) {
            Ok(file) => Some(SourceDir::from_file(path.clone(), file, owner).map_err(error)?),
            Err(Errno::ENOENT) => None,
            Err(Errno::ENOTDIR | Errno::ELOOP) => Some(open_share_link(root, &share, name, owner)?),
            Err(err) => return Err(error(err.into())),
        };
        Ok(Self { dir })
    }

    pub(in crate::upgrade) fn path(&self) -> Option<&Path> {
        self.dir.as_ref().map(|dir| dir.path.as_path())
    }

    pub(in crate::upgrade) fn validate(&self) -> Result<(), String> {
        match &self.dir {
            Some(dir) => dir.validate(),
            None => Ok(()),
        }
    }

    pub(in crate::upgrade) fn read(
        &self,
        directory: &str,
        name: &str,
    ) -> Result<Option<Vec<u8>>, String> {
        if [directory, name]
            .iter()
            .any(|part| matches!(*part, "" | "." | "..") || part.contains('/'))
        {
            return Err(format!("invalid share asset path {directory}/{name}"));
        }
        let Some(root) = &self.dir else {
            return Ok(None);
        };
        let path = root.path.join(directory).join(name);
        let open = || {
            let Some(dir) = optional_open(root.directory(OsStr::new(directory)))? else {
                return Ok(None);
            };
            dir.optional_file(OsStr::new(name))
        };
        let file = open().map_err(|err| format!("cannot open {}: {err}", path.display()))?;
        file.map(|file| super::read_asset(&path, file)).transpose()
    }
}

fn open_share_link(
    prefix: &Path,
    share: &InstallDir,
    name: &OsStr,
    owner: u32,
) -> Result<SourceDir, String> {
    let path = share.path.join(name);
    let io_error = |err| format!("{}: {err}", path.display());
    let link_stat = || fstatat(&share.file, name, AtFlags::AT_SYMLINK_NOFOLLOW).map_err(io_error);
    let before = link_stat()?;
    if before.st_mode & libc::S_IFMT != libc::S_IFLNK || ![0, owner].contains(&before.st_uid) {
        return Err(format!(
            "refusing untrusted share link at {}",
            path.display()
        ));
    }
    let target = readlinkat(&share.file, name).map_err(io_error)?;
    let after = link_stat()?;
    if (before.st_dev, before.st_ino, before.st_uid, before.st_mode)
        != (after.st_dev, after.st_ino, after.st_uid, after.st_mode)
    {
        return Err(format!(
            "share link changed while reading {}",
            path.display()
        ));
    }
    if target.is_empty() || target.as_bytes().contains(&0) {
        return Err(format!("invalid share link target at {}", path.display()));
    }
    let resolved = normalize_lexical(&share.path.join(target));
    if resolved == prefix || !resolved.starts_with(prefix) {
        return Err(format!(
            "share link {} must resolve inside {}",
            path.display(),
            prefix.display()
        ));
    }
    let dir = InstallDir::open_prefix(&resolved, owner)?.ok_or_else(|| {
        format!(
            "share link {} points to missing directory {}",
            path.display(),
            resolved.display()
        )
    })?;
    SourceDir::from_file(dir.path, dir.file, owner)
        .map_err(|err| format!("{}: {err}", resolved.display()))
}

pub(in crate::upgrade) struct SourceDir {
    path: PathBuf,
    file: File,
    pub(in crate::upgrade) owner: u32,
}

impl SourceDir {
    pub(super) fn contains(&self, name: &OsStr) -> io::Result<bool> {
        names(&self.file).map(|found| found.iter().any(|entry| entry == name))
    }

    pub(in crate::upgrade) fn open(path: &Path) -> Result<Self, String> {
        let meta =
            fs::symlink_metadata(path).map_err(|err| format!("{}: {err}", path.display()))?;
        let owner = if current_euid() == 0 {
            meta.uid()
        } else {
            current_euid()
        };
        Self::open_as(path, owner)
    }

    pub(in crate::upgrade) fn open_as(path: &Path, owner: u32) -> Result<Self, String> {
        let fd = open_trusted_dir_chain(path, Some(owner)).map_err(|e| e.to_string())?;
        Self::from_file(path.to_owned(), File::from(fd), owner)
            .map_err(|e| format!("{}: {e}", path.display()))
    }

    fn from_file(path: PathBuf, file: File, owner: u32) -> io::Result<Self> {
        check_owner(&file.metadata()?, owner, &path)?;
        Ok(Self { path, file, owner })
    }

    pub(super) fn directory(&self, name: &OsStr) -> io::Result<Self> {
        Self::from_file(
            self.path.join(name),
            open_child(&self.file, name)?,
            self.owner,
        )
    }

    pub(in crate::upgrade) fn file(&self, name: &OsStr) -> io::Result<File> {
        let file = File::from(openat(&self.file, name, INPUT_FLAGS, Mode::empty())?);
        let meta = file.metadata()?;
        let path = self.path.join(name);
        check_owner(&meta, self.owner, &path)?;
        if !meta.is_file() || meta.nlink() != 1 {
            return Err(io::Error::other(format!(
                "{} must be a regular file without hard links",
                path.display()
            )));
        }
        Ok(file)
    }

    pub(super) fn optional_file(&self, name: &OsStr) -> io::Result<Option<File>> {
        optional_open(self.file(name))
    }

    pub(in crate::upgrade) fn validate(&self) -> Result<(), String> {
        self.visit(None)
            .map_err(|err| format!("{}: {err}", self.path.display()))
    }

    pub(super) fn copy_into(&self, target: &File, name: &OsStr) -> io::Result<()> {
        let dir = make_child(target, name, 0o755)?;
        self.visit(Some(&dir))
    }

    fn visit(&self, destination: Option<&File>) -> io::Result<()> {
        for name in names(&self.file)? {
            let meta = fstatat(&self.file, name.as_os_str(), AtFlags::AT_SYMLINK_NOFOLLOW)?;
            match meta.st_mode & libc::S_IFMT {
                libc::S_IFDIR => self.visit_dir(&name, destination)?,
                libc::S_IFREG => {
                    let source = self.file(&name)?;
                    if let Some(dir) = destination {
                        let mode = if source.metadata()?.mode() & 0o111 != 0 {
                            0o755
                        } else {
                            0o644
                        };
                        write_file(source, dir, &name, mode)?;
                    }
                }
                _ => {
                    return Err(io::Error::other(format!(
                        "refusing non-regular entry {}",
                        self.path.join(name).display()
                    )));
                }
            }
        }
        Ok(())
    }

    fn visit_dir(&self, name: &OsStr, destination: Option<&File>) -> io::Result<()> {
        let src = self.directory(name)?;
        match destination {
            Some(dir) => src.copy_into(dir, name),
            None => src.visit(None),
        }
    }
}

fn optional_open<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

fn check_owner(meta: &Metadata, owner: u32, path: &Path) -> io::Result<()> {
    if (meta.uid() != 0 && meta.uid() != owner) || meta.mode() & 0o6022 != 0 {
        return Err(io::Error::other(format!(
            "untrusted owner or permissions at {} (uid {}, mode {:04o})",
            path.display(),
            meta.uid(),
            meta.mode() & 0o7777
        )));
    }
    Ok(())
}

pub(super) fn names(dir: &File) -> io::Result<Vec<OsString>> {
    Dir::openat(dir, ".", DIR_FLAGS, Mode::empty())?
        .into_iter()
        .filter_map(|entry| match entry {
            Ok(entry) if matches!(entry.file_name().to_bytes(), b"." | b"..") => None,
            Ok(entry) => Some(Ok(
                OsStr::from_bytes(entry.file_name().to_bytes()).to_owned()
            )),
            Err(err) => Some(Err(err.into())),
        })
        .collect()
}

pub(super) fn write_file(mut input: File, dir: &File, name: &OsStr, mode: u32) -> io::Result<File> {
    let mut output = File::from(openat(
        dir,
        name,
        OUTPUT_FLAGS,
        Mode::S_IRUSR | Mode::S_IWUSR,
    )?);
    io::copy(&mut input, &mut output)?;
    output.set_permissions(Permissions::from_mode(mode))?;
    Ok(output)
}

pub(super) fn open_regular(path: &Path) -> io::Result<File> {
    require_regular(open(path, INPUT_FLAGS, Mode::empty())?.into())
}

pub(super) fn open_regular_at(dir: &OwnedFd, name: &OsStr) -> io::Result<File> {
    require_regular(openat(dir, name, INPUT_FLAGS, Mode::empty())?.into())
}

fn require_regular(file: File) -> io::Result<File> {
    if !file.metadata()?.is_file() {
        return Err(Errno::EINVAL.into());
    }
    Ok(file)
}

#[cfg(test)]
#[path = "../../../tests/integration/upgrade/install_source.rs"]
mod tests;
