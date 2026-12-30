//! New private files and directories, below a parent that is reached without following links.

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

use foreman_ipc::cli::CliError;
use foreman_ipc::current_euid;
use foreman_ipc::privilege::has_extended_acl;
use nix::errno::Errno;
use nix::fcntl::{OFlag, open, openat};
use nix::sys::stat::{FileStat, Mode, SFlag, fstat, mkdirat};
use nix::unistd::{UnlinkatFlags, unlinkat};

use crate::upgrade::install::dirs::{DIR_FLAGS, open_child, system_alias};

/// Opens the parent directory of `path`, and returns it with the last name of `path`. Of all links,
/// only those of the system itself are accepted, such as `/tmp` on macOS.
fn open_parent(path: &Path) -> io::Result<(File, &OsStr)> {
    let name = path.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "the path must name a new entry",
        )
    })?;
    let absolute = std::path::absolute(path)?;
    let root = File::from(open("/", DIR_FLAGS, Mode::empty())?);
    let mut dir = root.try_clone()?;
    let mut here = PathBuf::from("/");
    for part in absolute.parent().into_iter().flat_map(Path::components) {
        match part {
            Component::Normal(name) => here.push(name),
            Component::ParentDir => {
                here.pop();
            }
            _ => continue,
        }
        let name = part.as_os_str();
        dir = match open_child(&dir, name) {
            Err(Errno::ENOTDIR | Errno::ELOOP) => {
                system_alias(&root, &dir, &here, name, current_euid())?
            }
            opened => opened?,
        };
    }
    Ok((dir, name))
}

/// Creates the directory `path`. A trailing `/` is accepted.
pub(crate) fn create_dir(path: &Path) -> io::Result<File> {
    let (parent, name) = open_parent(path)?;
    new_dir(&parent, name)
}

/// Creates the file `path`. A path that can only name a directory, such as `out/`, is refused.
pub(crate) fn create_file(path: &Path) -> io::Result<File> {
    let (parent, name) = open_parent(path)?;
    if !path.as_os_str().as_bytes().ends_with(name.as_bytes()) {
        return Err(Errno::EISDIR.into());
    }
    new_file(&parent, name)
}

/// Creates a directory that only this account can use, or leaves nothing behind.
pub(crate) fn new_dir(parent: &File, name: &OsStr) -> io::Result<File> {
    mkdirat(parent, name, Mode::S_IRWXU)?;
    let opened = open_child(parent, name).map_err(Into::into);
    let others = Mode::S_IRWXG | Mode::S_IRWXO;
    opened
        .and_then(|dir| {
            check_private(dir, |stat| {
                !Mode::from_bits_truncate(stat.st_mode).intersects(others)
            })
        })
        .inspect_err(|_| {
            let _ = unlinkat(parent, name, UnlinkatFlags::RemoveDir);
        })
}

/// Creates a file that only this account can use, or leaves nothing behind.
pub(crate) fn new_file(parent: &File, name: &OsStr) -> io::Result<File> {
    let flags =
        OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_WRONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    let mode = Mode::S_IRUSR | Mode::S_IWUSR;
    let file = File::from(openat(parent, name, flags, mode)?);
    check_private(file, |stat| {
        SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT == SFlag::S_IFREG
            && Mode::from_bits_truncate(stat.st_mode) == mode
            && stat.st_nlink == 1
    })
    .inspect_err(|_| {
        let _ = unlinkat(parent, name, UnlinkatFlags::NoRemoveDir);
    })
}

fn check_private<F: AsFd>(created: F, is_private: impl Fn(&FileStat) -> bool) -> io::Result<F> {
    let stat = fstat(&created)?;
    if stat.st_uid != current_euid() || !is_private(&stat) || has_extended_acl(&created)? {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "other accounts would have access to it",
        ));
    }
    Ok(created)
}

/// Adds to the error that what was written to `path` before it is incomplete.
pub(crate) fn incomplete(error: CliError, path: &Path) -> CliError {
    match error {
        CliError::Runtime {
            message,
            code,
            exit_code,
        } => CliError::Runtime {
            message: format!("{message}; {} is incomplete", path.display()),
            code,
            exit_code,
        },
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::MetadataExt;

    use super::*;

    #[test]
    fn open_parent_accepts_system_tmp_alias_without_writing() {
        let (dir, name) = open_parent(Path::new("/tmp/new-entry")).unwrap();
        assert_eq!(name, OsStr::new("new-entry"));
        let opened = dir.metadata().unwrap();
        let expected = std::fs::metadata("/tmp").unwrap();
        assert_eq!(
            (opened.dev(), opened.ino()),
            (expected.dev(), expected.ino())
        );
    }
}
